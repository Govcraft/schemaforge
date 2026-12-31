use std::collections::HashSet;
use std::str::FromStr;

use tracing::instrument;

use std::collections::BTreeMap;

use schema_forge_core::types::{
    Annotation, BytesConstraints, Cardinality, DefaultValue, EnumColor, EnumVariants,
    ExportFlatten, ExportFormat, FieldAnnotation, FieldDefinition, FieldModifier, FieldName,
    FieldType, FileAccess, FileConstraints, FloatConstraints, FormatType, HookEvent,
    IntegerConstraints, ListHint, MimePattern, SchemaDefinition, SchemaId, SchemaName,
    SchemaVersion, TenantKind, TextConstraints, WidgetType, EXPORT_BUNDLE_FILES_DEFAULT,
};

use crate::error::{DslError, Span};
use crate::lexer::SpannedToken;
use crate::token::Token;

/// Parsed result of mixed named parameters (lists + scalar strings).
struct MixedParams {
    lists: Vec<(String, Vec<String>)>,
    scalars: Vec<(String, String)>,
}

/// Canonical export-format token list, for `@export(formats: [...])` diagnostics.
const VALID_EXPORT_FORMATS: &[&str] = &["csv", "ndjson", "xlsx", "zip"];

/// Canonical `@exportable(flatten: ...)` hint vocabulary, for diagnostics.
const VALID_EXPORT_FLATTEN: &[&str] = &["json"];

/// Annotations accepted before `schema`.
pub const SCHEMA_ANNOTATIONS: &[&str] = &[
    "access",
    "dashboard",
    "display",
    "export",
    "hook",
    "system",
    "tenant",
    "version",
    "webhook",
];

/// Annotations accepted after a field's type and modifiers.
pub const FIELD_ANNOTATIONS: &[&str] = &[
    "compute",
    "default",
    "enum_colors",
    "exportable",
    "field_access",
    "format",
    "hidden",
    "kanban_column",
    "list",
    "owner",
    "renamed_from",
    "require",
    "widget",
];

/// Type names accepted in a field definition.
pub const TYPE_NAMES: &[&str] = &[
    "text",
    "richtext",
    "integer",
    "float",
    "boolean",
    "datetime",
    "duration",
    "bytes",
    "enum",
    "json",
    "file",
    "composite",
    "map",
];

/// Modifiers accepted after a field's type.
pub const MODIFIERS: &[&str] = &["required", "indexed", "unique", "default"];

/// Recursive descent parser for the SchemaDSL grammar.
///
/// Consumes a flat list of spanned tokens produced by the lexer
/// and produces a list of `SchemaDefinition` values.
struct Parser {
    tokens: Vec<SpannedToken>,
    pos: usize,
    /// Mistakes found so far. Parsing continues past each one so that a single
    /// run reports every independent mistake.
    errors: Vec<DslError>,
    /// The full DSL source, retained so that CEL expression diagnostics can be
    /// mapped to an absolute `line:column` in the schema file.
    source: String,
    /// Scratch buffer of rule expressions (`@require`/`@compute`/`@default`)
    /// collected while parsing the *current* field's annotations. Drained by
    /// [`Parser::parse_field`] into the per-schema buffer, tagged with the
    /// just-parsed field name. Each entry is `(role, raw_expr, span)`.
    current_field_rules: Vec<(schema_forge_cel::RuleRole, String, Span)>,
    /// Spans of `@exportable` annotations seen on the *current* field. Drained by
    /// [`Parser::parse_field`] into a per-schema buffer so the fail-closed
    /// "`@exportable` without `@export`" check can report a `line:column` that
    /// points at the offending annotation.
    current_field_exportable_spans: Vec<Span>,
}

/// One `@exportable` annotation site collected during a schema's field parse,
/// ready for the post-parse fail-closed check against the entity's `@export`.
struct ExportableSite {
    field_name: String,
    span: Span,
}

/// One rule expression collected during a schema's field parse, ready for the
/// post-parse static type-check pass.
struct RuleSite {
    field_name: String,
    role: schema_forge_cel::RuleRole,
    expr: String,
    span: Span,
}

impl Parser {
    fn new(tokens: Vec<SpannedToken>, source: &str) -> Self {
        Self {
            tokens,
            pos: 0,
            errors: Vec::new(),
            source: source.to_string(),
            current_field_rules: Vec::new(),
            current_field_exportable_spans: Vec::new(),
        }
    }

    // -- Cursor helpers --

    fn peek(&self) -> Option<&SpannedToken> {
        self.tokens.get(self.pos)
    }

    fn peek_token(&self) -> Option<&Token> {
        self.peek().map(|st| &st.token)
    }

    fn advance(&mut self) -> Option<SpannedToken> {
        if self.pos < self.tokens.len() {
            let tok = self.tokens[self.pos].clone();
            self.pos += 1;
            Some(tok)
        } else {
            None
        }
    }

    fn expect(&mut self, expected: &Token) -> Result<SpannedToken, DslError> {
        match self.advance() {
            Some(st) if st.token == *expected => Ok(st),
            Some(st) => Err(DslError::UnexpectedToken {
                expected: expected.description().to_string(),
                found: format!("{} ('{}')", st.token.description(), st.text),
                span: st.span,
            }),
            None => Err(DslError::UnexpectedEndOfInput {
                expected: expected.description().to_string(),
            }),
        }
    }

    fn current_span(&self) -> Span {
        self.peek().map(|st| st.span.clone()).unwrap_or_else(|| {
            // Point to end of last token, or 0..0 if empty
            self.tokens
                .last()
                .map(|st| Span::new(st.span.end, st.span.end))
                .unwrap_or(Span::new(0, 0))
        })
    }

    // -- Grammar productions --

    /// Keep `error` unless something was already reported at the same place.
    fn record(&mut self, error: DslError) {
        if !self.errors.iter().any(|known| known.span() == error.span()) {
            self.errors.push(error);
        }
    }

    fn token_at(&self, index: usize) -> Option<&Token> {
        self.tokens.get(index).map(|st| &st.token)
    }

    fn is_name_at(&self, index: usize) -> bool {
        self.token_at(index)
            .is_some_and(|token| *token == Token::Ident || is_contextual_ident(token))
    }

    /// Whether a field definition (`name:`) starts at `index`.
    fn is_field_start(&self, index: usize) -> bool {
        self.is_name_at(index) && self.token_at(index + 1) == Some(&Token::Colon)
    }

    fn starts_line(&self, index: usize) -> bool {
        let Some(previous) = index.checked_sub(1).and_then(|i| self.tokens.get(i)) else {
            return true;
        };
        self.source[previous.span.end..self.tokens[index].span.start].contains('\n')
    }

    /// Whether a new schema starts at `index`: `schema Name {`, optionally
    /// preceded by schema annotations. This never holds inside a well-formed
    /// schema body, so there it means that a closing brace is missing.
    fn is_schema_start(&self, mut index: usize) -> bool {
        while self.token_at(index) == Some(&Token::At) {
            let known = self
                .tokens
                .get(index + 1)
                .is_some_and(|name| SCHEMA_ANNOTATIONS.contains(&name.text.as_str()));
            if !known {
                return false;
            }
            index += 2;
            if self.token_at(index) == Some(&Token::LParen) {
                let mut depth = 0usize;
                loop {
                    match self.token_at(index) {
                        Some(Token::LParen) => depth += 1,
                        Some(Token::RParen) => depth -= 1,
                        None => return false,
                        _ => {}
                    }
                    index += 1;
                    if depth == 0 {
                        break;
                    }
                }
            }
            if self.token_at(index) == Some(&Token::TripleStringLiteral) {
                index += 1;
            }
        }
        self.token_at(index) == Some(&Token::Schema)
            && self.is_name_at(index + 1)
            && self.token_at(index + 2) == Some(&Token::LBrace)
    }

    /// file = schema_def*
    fn parse_file(mut self) -> Result<Vec<SchemaDefinition>, Vec<DslError>> {
        let mut schemas = Vec::new();

        while self.peek().is_some() {
            let start = self.pos;
            match self.parse_schema() {
                Ok(Some(schema)) => schemas.push(schema),
                Ok(None) => {}
                Err(e) => {
                    self.record(e);
                    self.recover_to_next_schema(start);
                }
            }
        }

        if self.errors.is_empty() {
            Ok(schemas)
        } else {
            Err(self.errors)
        }
    }

    /// Skip to the next schema after the one starting at token `start` failed.
    fn recover_to_next_schema(&mut self, start: usize) {
        // The token that caused the error is already consumed, and may itself
        // be the start of the next schema.
        self.pos = self.pos.saturating_sub(1).max(start + 1);
        while self.peek().is_some() && !self.is_schema_start(self.pos) {
            self.advance();
        }
    }

    /// Skip to the next field after the one starting at token `start` failed.
    ///
    /// Stops at the next `name:`, at the brace closing this body, or at a new
    /// schema. Scanning from the field's start, rather than from the error,
    /// keeps track of the parentheses and braces the field had opened.
    fn recover_to_next_field(&mut self, start: usize) {
        let error_at = self.pos.saturating_sub(1).max(start);
        let mut parens = 0usize;
        let mut braces = 0usize;
        let mut index = start;
        while index < self.tokens.len() {
            if index > start {
                let past_unclosed_paren = index > error_at && self.starts_line(index);
                if self.is_schema_start(index)
                    || (braces == 0
                        && if parens == 0 {
                            // No field continues with a plain word on a new
                            // line, so one there is a field missing its colon.
                            self.is_field_start(index)
                                || (self.token_at(index) == Some(&Token::Ident)
                                    && self.starts_line(index))
                        } else {
                            past_unclosed_paren && self.is_field_start(index)
                        })
                {
                    break;
                }
            }
            match self.tokens[index].token {
                Token::LParen => parens += 1,
                Token::RParen => parens = parens.saturating_sub(1),
                Token::LBrace => braces += 1,
                Token::RBrace if braces == 0 => break,
                Token::RBrace => braces -= 1,
                _ => {}
            }
            index += 1;
        }
        self.pos = index;
    }

    /// schema_def = annotation* "schema" IDENT "{" field_def* "}"
    ///
    /// Returns `None` when the schema was read to its end but had mistakes,
    /// which are then in [`Parser::errors`].
    fn parse_schema(&mut self) -> Result<Option<SchemaDefinition>, DslError> {
        let errors_before = self.errors.len();
        // Reset per-field rule scratch so state never leaks between schemas.
        self.current_field_rules.clear();
        self.current_field_exportable_spans.clear();
        let mut rule_sites: Vec<RuleSite> = Vec::new();
        let mut exportable_sites: Vec<ExportableSite> = Vec::new();

        let schema_start = self.current_span().start;
        let (annotations, annotation_spans) = self.parse_annotations()?;

        self.expect(&Token::Schema)?;

        let name_tok = self.expect_ident("schema name")?;
        let schema_name = SchemaName::new(&name_tok.text);
        if schema_name.is_err() {
            self.record(DslError::InvalidSchemaName {
                name: name_tok.text.clone(),
                span: name_tok.span.clone(),
            });
        }

        let brace_at = self.pos;
        if let Err(error) = self.expect(&Token::LBrace) {
            if !self.is_field_start(brace_at) {
                return Err(error);
            }
            // Only the brace is missing, so read the body as if it were there.
            self.record(error);
            self.pos = brace_at;
        }

        let (fields, field_spans) = self.parse_fields(&mut rule_sites, &mut exportable_sites);

        let rbrace = self.expect(&Token::RBrace)?;
        let schema_span = Span::new(schema_start, rbrace.span.end);

        let schema_name = match schema_name {
            Ok(name) if self.errors.len() == errors_before => name,
            // The checks below need the whole schema: run on what is left of a
            // broken one, they would report mistakes that are not there.
            _ => return Ok(None),
        };

        if fields.is_empty() {
            self.record(DslError::EmptySchema {
                name: schema_name.as_str().to_string(),
                span: name_tok.span,
            });
            return Ok(None);
        }

        self.check_duplicate_fields(&fields, &field_spans);
        if self.errors.len() > errors_before {
            return Ok(None);
        }

        // Static type-check every rule expression against the field types.
        // Field names are now known-unique, so each `RuleSite` maps to exactly
        // one field.
        for site in &rule_sites {
            if let Err(error) = self.check_rule_types(&fields, std::slice::from_ref(site)) {
                self.record(error);
            }
        }

        // Validate no duplicate annotation kinds
        let mut seen_kinds = HashSet::new();
        for (ann, span) in annotations.iter().zip(annotation_spans) {
            if !seen_kinds.insert(ann.kind().to_string()) {
                self.record(DslError::DuplicateAnnotation {
                    kind: ann.kind().to_string(),
                    span,
                });
            }
        }

        // Fail-closed export gate: a field may only carry `@exportable` on an
        // entity that itself declares `@export`. The absence of `@export` denies
        // every field's export eligibility, regardless of read access.
        let has_export = annotations
            .iter()
            .any(|a| matches!(a, Annotation::Export { .. }));
        if !has_export {
            for site in exportable_sites {
                let (line, column) = line_col_at(&self.source, site.span.start);
                self.record(DslError::ExportableWithoutExport {
                    field: site.field_name,
                    schema: schema_name.as_str().to_string(),
                    line,
                    column,
                    span: site.span,
                });
            }
        }

        // Validate at most one `@list(primary)` across the schema's fields.
        let mut first_primary: Option<String> = None;
        for (field, span) in fields.iter().zip(&field_spans) {
            if field.list_hint() == Some(ListHint::Primary) {
                match &first_primary {
                    None => first_primary = Some(field.name.as_str().to_string()),
                    Some(first) => {
                        let error = DslError::MultiplePrimaryListHints {
                            first_field: first.clone(),
                            second_field: field.name.as_str().to_string(),
                            span: span.clone(),
                        };
                        self.record(error);
                    }
                }
            }
        }

        if self.errors.len() > errors_before {
            return Ok(None);
        }

        SchemaDefinition::new(SchemaId::new(), schema_name, fields, annotations)
            .map(Some)
            .map_err(|e| DslError::CoreSchemaError {
                source: e,
                span: schema_span,
            })
    }

    fn check_duplicate_fields(&mut self, fields: &[FieldDefinition], spans: &[Span]) {
        let mut seen = HashSet::new();
        for (field, span) in fields.iter().zip(spans) {
            if !seen.insert(field.name.as_str()) {
                self.record(DslError::DuplicateFieldName {
                    name: field.name.as_str().to_string(),
                    span: span.clone(),
                });
            }
        }
    }

    /// Statically type-check each collected rule expression against its field's
    /// declared type (#104). The expressions were already syntactically validated
    /// at annotation-parse time; if one somehow fails to re-parse here it is
    /// skipped (the syntactic-error path already reported it). Returns the first
    /// type error found.
    fn check_rule_types(
        &self,
        fields: &[FieldDefinition],
        rule_sites: &[RuleSite],
    ) -> Result<(), DslError> {
        if rule_sites.is_empty() {
            return Ok(());
        }
        let env = schema_forge_cel::rule_type_env(
            fields.iter().map(|f| (f.name.as_str(), &f.field_type)),
        );
        for site in rule_sites {
            let Some(field) = fields.iter().find(|f| f.name.as_str() == site.field_name) else {
                continue;
            };
            let Ok(expr) = schema_forge_cel::parse(&site.expr) else {
                continue;
            };
            if let Err(type_err) =
                schema_forge_cel::check_rule(site.role, &field.field_type, &env, &expr)
            {
                let content_start = site.span.start + 1;
                let (line, column) = line_col_at(&self.source, content_start);
                return Err(DslError::RuleTypeError {
                    message: type_err.message,
                    line,
                    column,
                    span: site.span.clone(),
                });
            }
            // Validate any `related.<F>.<…>` cross-entity-read paths (#95): the
            // role must be @require, and `F` must be a declared Relation{One}
            // field on this schema. Deep multi-hop is enforced at runtime, where
            // the target schemas are available (the per-schema DSL pass does not
            // have F's target schema fields).
            self.check_related_paths(fields, site, &expr)?;
        }
        Ok(())
    }

    /// Validate the cross-entity-read paths in one rule expression (#95).
    ///
    /// Rejects `related.*` in `@compute`/`@default`, and in `@require` rejects a
    /// `related.<F>` where `F` is not a declared `Relation{One}` field on this
    /// schema (unknown / non-relation → [`DslError::CrossEntityReadUnknownRelation`],
    /// to-many → [`DslError::CrossEntityReadToMany`]).
    fn check_related_paths(
        &self,
        fields: &[FieldDefinition],
        site: &RuleSite,
        expr: &schema_forge_cel::Expr,
    ) -> Result<(), DslError> {
        use schema_forge_cel::RuleRole;
        use schema_forge_core::types::{Cardinality, FieldType};

        let paths = schema_forge_cel::related_paths(expr);
        if paths.is_empty() {
            return Ok(());
        }
        let content_start = site.span.start + 1;
        let (line, column) = line_col_at(&self.source, content_start);

        for path in &paths {
            // Cross-entity reads are @require-only.
            let disallowed_role = match site.role {
                RuleRole::Require => None,
                RuleRole::Compute => Some("@compute"),
                RuleRole::Default => Some("@default"),
            };
            if let Some(role) = disallowed_role {
                return Err(DslError::CrossEntityReadNotAllowedInRole {
                    role,
                    relation: path.relation.clone(),
                    line,
                    column,
                    span: site.span.clone(),
                });
            }

            // F must be a declared Relation{One} field on this schema.
            let relation_field = fields.iter().find(|f| f.name.as_str() == path.relation);
            match relation_field.map(|f| &f.field_type) {
                Some(FieldType::Relation {
                    cardinality: Cardinality::One,
                    ..
                }) => {}
                Some(FieldType::Relation {
                    cardinality: Cardinality::Many,
                    ..
                }) => {
                    return Err(DslError::CrossEntityReadToMany {
                        relation: path.relation.clone(),
                        line,
                        column,
                        span: site.span.clone(),
                    });
                }
                // Not a declared field, or a non-relation field, or a future
                // non-exhaustive cardinality: reject as an unresolvable relation.
                _ => {
                    return Err(DslError::CrossEntityReadUnknownRelation {
                        relation: path.relation.clone(),
                        line,
                        column,
                        span: site.span.clone(),
                    });
                }
            }
        }
        Ok(())
    }

    /// annotation* (zero or more leading annotations)
    ///
    /// Also returns the span of each annotation's name.
    fn parse_annotations(&mut self) -> Result<(Vec<Annotation>, Vec<Span>), DslError> {
        let mut annotations = Vec::new();
        let mut spans = Vec::new();
        while self.peek_token() == Some(&Token::At) {
            let start = self.current_span().start;
            let end = self
                .tokens
                .get(self.pos + 1)
                .map_or(start + 1, |t| t.span.end);
            annotations.push(self.parse_annotation()?);
            spans.push(Span::new(start, end));
        }
        Ok((annotations, spans))
    }

    /// annotation = "@" IDENT ("(" ... ")")?
    fn parse_annotation(&mut self) -> Result<Annotation, DslError> {
        self.expect(&Token::At)?;
        let name_tok = self.expect_ident("annotation name")?;

        let annotation = match name_tok.text.as_str() {
            "system" => Annotation::System,
            "version" => {
                self.expect(&Token::LParen)?;
                let value_tok = self.expect_integer_literal()?;
                let version_num = parse_i64(&value_tok.text, &value_tok.span)? as u32;
                let version =
                    SchemaVersion::new(version_num).map_err(|e| DslError::CoreSchemaError {
                        source: e,
                        span: value_tok.span.clone(),
                    })?;
                self.expect(&Token::RParen)?;
                Annotation::Version { version }
            }
            "display" => {
                self.expect(&Token::LParen)?;
                let value_tok = self.expect_string_literal()?;
                let field_str = unquote_string(&value_tok.text);
                let field = FieldName::new(&field_str).map_err(|_| DslError::InvalidFieldName {
                    name: field_str.clone(),
                    span: value_tok.span.clone(),
                })?;
                self.expect(&Token::RParen)?;
                Annotation::Display { field }
            }
            "access" => {
                self.expect(&Token::LParen)?;
                let lists = self.parse_named_string_lists()?;
                self.expect(&Token::RParen)?;
                Annotation::Access {
                    read: extract_string_list(&lists, "read"),
                    write: extract_string_list(&lists, "write"),
                    delete: extract_string_list(&lists, "delete"),
                    cross_tenant_read: extract_string_list(&lists, "cross_tenant_read"),
                }
            }
            "dashboard" => {
                self.expect(&Token::LParen)?;
                let params = self.parse_named_mixed_params()?;
                self.expect(&Token::RParen)?;
                let widgets = extract_string_list(&params.lists, "widgets");
                let layout = extract_optional_string(&params.scalars, "layout");
                let group_by = extract_optional_string(&params.scalars, "group_by");
                let sort_default = extract_optional_string(&params.scalars, "sort_default");
                Annotation::Dashboard {
                    widgets,
                    layout,
                    group_by,
                    sort_default,
                }
            }
            "tenant" => {
                self.expect(&Token::LParen)?;
                let tok = self.expect_ident("tenant kind")?;
                let kind = match tok.text.as_str() {
                    "root" => TenantKind::Root,
                    "parent" => {
                        self.expect(&Token::Colon)?;
                        let schema_tok = self.expect_string_literal()?;
                        let schema_str = unquote_string(&schema_tok.text);
                        let parent = SchemaName::new(&schema_str).map_err(|_| {
                            DslError::InvalidSchemaName {
                                name: schema_str,
                                span: schema_tok.span.clone(),
                            }
                        })?;
                        TenantKind::Child { parent }
                    }
                    other => {
                        return Err(DslError::UnexpectedToken {
                            expected: "'root' or 'parent'".to_string(),
                            found: format!("'{other}'"),
                            span: tok.span,
                        });
                    }
                };
                self.expect(&Token::RParen)?;
                Annotation::Tenant(kind)
            }
            "hook" => {
                self.expect(&Token::LParen)?;
                let event_tok = self.expect_ident("hook event")?;
                let event = event_tok.text.parse::<HookEvent>().map_err(|()| {
                    let expected = HookEvent::ALL
                        .iter()
                        .map(|e| e.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    DslError::UnexpectedToken {
                        expected: format!("one of: {expected}"),
                        found: format!("'{}'", event_tok.text),
                        span: event_tok.span.clone(),
                    }
                })?;
                self.expect(&Token::RParen)?;
                let intent_tok = self.expect_triple_string_literal()?;
                let intent = unquote_triple_string(&intent_tok.text);
                Annotation::Hook { event, intent }
            }
            "webhook" => {
                if self.peek_token() == Some(&Token::LParen) {
                    self.expect(&Token::LParen)?;
                    let params = self.parse_named_mixed_params()?;
                    self.expect(&Token::RParen)?;
                    let events = extract_string_list(&params.lists, "events");
                    let valid_events = ["created", "updated", "deleted"];
                    for ev in &events {
                        if !valid_events.contains(&ev.as_str()) {
                            return Err(DslError::UnexpectedToken {
                                expected: "one of: created, updated, deleted".to_string(),
                                found: format!("'{ev}'"),
                                span: name_tok.span.clone(),
                            });
                        }
                    }
                    let url = extract_optional_string(&params.scalars, "url");
                    let secret = extract_optional_string(&params.scalars, "secret");
                    Annotation::Webhook {
                        events,
                        url,
                        secret,
                    }
                } else {
                    Annotation::Webhook {
                        events: vec![],
                        url: None,
                        secret: None,
                    }
                }
            }
            "export" => self.parse_export_annotation()?,
            other => {
                return Err(DslError::UnknownAnnotation {
                    name: other.to_string(),
                    span: name_tok.span,
                    on_field: false,
                });
            }
        };

        Ok(annotation)
    }

    /// Parse `@export(formats: [csv, ndjson, ...], bundle_files: bool, max_rows: N)`.
    /// The annotation name has been consumed. `formats` is a bracketed list of
    /// bare format idents (validated against the canonical vocabulary and
    /// required to be non-empty), `bundle_files` is a `true`/`false` keyword
    /// (defaulting to `false` when omitted), and `max_rows` is an integer literal.
    fn parse_export_annotation(&mut self) -> Result<Annotation, DslError> {
        self.expect(&Token::LParen)?;

        let mut formats: Option<Vec<ExportFormat>> = None;
        let mut bundle_files: Option<bool> = None;
        let mut max_rows: Option<u64> = None;

        if self.peek_token() != Some(&Token::RParen) {
            loop {
                let key_tok = self.expect_ident("export parameter name")?;
                self.expect(&Token::Colon)?;
                match key_tok.text.as_str() {
                    "formats" => formats = Some(self.parse_export_formats()?),
                    "bundle_files" => bundle_files = Some(self.expect_bool_literal()?),
                    "max_rows" => {
                        let val_tok = self.expect_integer_literal()?;
                        let n = parse_i64(&val_tok.text, &val_tok.span)?;
                        max_rows = Some(u64::try_from(n).map_err(|_| {
                            DslError::InvalidIntegerLiteral {
                                text: val_tok.text.clone(),
                                span: val_tok.span.clone(),
                            }
                        })?);
                    }
                    other => {
                        return Err(DslError::UnexpectedToken {
                            expected: "one of: formats, bundle_files, max_rows".to_string(),
                            found: format!("'{other}'"),
                            span: key_tok.span,
                        });
                    }
                }
                if self.peek_token() == Some(&Token::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
        }

        let close = self.expect(&Token::RParen)?;

        let formats = formats.ok_or(DslError::MissingExportParam {
            param: "formats",
            span: close.span.clone(),
        })?;
        let max_rows = max_rows.ok_or(DslError::MissingExportParam {
            param: "max_rows",
            span: close.span,
        })?;

        Ok(Annotation::Export {
            formats,
            bundle_files: bundle_files.unwrap_or(EXPORT_BUNDLE_FILES_DEFAULT),
            max_rows,
        })
    }

    /// Parse the bracketed `formats: [...]` list of bare export-format idents,
    /// validating each token against the canonical vocabulary and rejecting an
    /// empty list (export is fail-closed).
    fn parse_export_formats(&mut self) -> Result<Vec<ExportFormat>, DslError> {
        let open = self.expect(&Token::LBracket)?;
        let mut formats = Vec::new();
        if self.peek_token() == Some(&Token::RBracket) {
            let close = self.advance().expect("peeked RBracket");
            return Err(DslError::EmptyExportFormats {
                span: Span::new(open.span.start, close.span.end),
            });
        }
        loop {
            let fmt_tok = self.expect_ident("export format")?;
            let fmt = ExportFormat::from_str(&fmt_tok.text).map_err(|()| {
                DslError::UnknownExportFormat {
                    value: fmt_tok.text.clone(),
                    valid: VALID_EXPORT_FORMATS,
                    span: fmt_tok.span.clone(),
                }
            })?;
            formats.push(fmt);
            if self.peek_token() == Some(&Token::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        self.expect(&Token::RBracket)?;
        Ok(formats)
    }

    /// Parse named string lists: `key: ["a", "b"], key2: ["c"]`
    fn parse_named_string_lists(&mut self) -> Result<Vec<(String, Vec<String>)>, DslError> {
        let mut result = Vec::new();
        if self.peek_token() == Some(&Token::RParen) {
            return Ok(result);
        }
        loop {
            let key_tok = self.expect_ident("list name")?;
            self.expect(&Token::Colon)?;
            let values = self.parse_string_list()?;
            result.push((key_tok.text.clone(), values));
            if self.peek_token() == Some(&Token::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        Ok(result)
    }

    /// Parse named mixed parameters: `key: ["list"], key2: "value"`
    /// Handles both string lists and scalar string values.
    fn parse_named_mixed_params(&mut self) -> Result<MixedParams, DslError> {
        let mut lists = Vec::new();
        let mut scalars = Vec::new();
        if self.peek_token() == Some(&Token::RParen) {
            return Ok(MixedParams { lists, scalars });
        }
        loop {
            let key_tok = self.expect_ident("parameter name")?;
            self.expect(&Token::Colon)?;
            if self.peek_token() == Some(&Token::LBracket) {
                let values = self.parse_string_list()?;
                lists.push((key_tok.text.clone(), values));
            } else {
                let val_tok = self.expect_string_literal()?;
                scalars.push((key_tok.text.clone(), unquote_string(&val_tok.text)));
            }
            if self.peek_token() == Some(&Token::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        Ok(MixedParams { lists, scalars })
    }

    /// Parse a bracketed string list: `["a", "b", "c"]`
    fn parse_string_list(&mut self) -> Result<Vec<String>, DslError> {
        self.expect(&Token::LBracket)?;
        let mut items = Vec::new();
        if self.peek_token() == Some(&Token::RBracket) {
            self.advance();
            return Ok(items);
        }
        loop {
            let tok = self.expect_string_literal()?;
            items.push(unquote_string(&tok.text));
            if self.peek_token() == Some(&Token::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        self.expect(&Token::RBracket)?;
        Ok(items)
    }

    /// field_def* (zero or more fields until '}')
    ///
    /// Also returns the span of each field's name. A field with a mistake is
    /// recorded and left out, and reading continues with the next one.
    fn parse_fields(
        &mut self,
        rule_sites: &mut Vec<RuleSite>,
        exportable_sites: &mut Vec<ExportableSite>,
    ) -> (Vec<FieldDefinition>, Vec<Span>) {
        let mut fields = Vec::new();
        let mut spans = Vec::new();
        while self.peek_token() != Some(&Token::RBrace)
            && self.peek().is_some()
            && !self.is_schema_start(self.pos)
        {
            let start = self.pos;
            let span = self.current_span();
            let result = if !fields.is_empty() && self.is_stray_modifier() {
                Err(DslError::UnknownModifier {
                    name: self.tokens[start].text.clone(),
                    span: span.clone(),
                })
            } else {
                self.parse_field(rule_sites, exportable_sites)
            };
            match result {
                Ok(field) => {
                    fields.push(field);
                    spans.push(span);
                }
                Err(error) => {
                    self.record(error);
                    self.current_field_rules.clear();
                    self.current_field_exportable_spans.clear();
                    self.recover_to_next_field(start);
                }
            }
        }
        (fields, spans)
    }

    /// Whether the next token is an unknown word after a field's type, such as
    /// `optional` in `name: text optional`.
    fn is_stray_modifier(&self) -> bool {
        self.peek_token() == Some(&Token::Ident)
            && self.token_at(self.pos + 1) != Some(&Token::Colon)
            && !self.starts_line(self.pos)
    }

    /// field_def = IDENT ":" type_expr modifier* field_annotation*
    ///
    /// Drains any rule expressions collected for this field (in
    /// [`Parser::current_field_rules`]) into `rule_sites`, and any `@exportable`
    /// annotation spans (in [`Parser::current_field_exportable_spans`]) into
    /// `exportable_sites`, tagging each with the just-parsed field name for the
    /// schema's post-parse type-check and fail-closed passes.
    fn parse_field(
        &mut self,
        rule_sites: &mut Vec<RuleSite>,
        exportable_sites: &mut Vec<ExportableSite>,
    ) -> Result<FieldDefinition, DslError> {
        let name_tok = self.expect_ident("field name")?;
        let field_name =
            FieldName::new(&name_tok.text).map_err(|_| DslError::InvalidFieldName {
                name: name_tok.text.clone(),
                span: name_tok.span.clone(),
            })?;

        self.expect(&Token::Colon)?;

        let field_type = self.parse_type()?;
        let modifiers = self.parse_modifiers(&field_type)?;
        let field_annotations = self.parse_field_annotations(&field_type)?;

        // The field name is now known; tag every rule collected for this field.
        let field_name_str = field_name.as_str().to_string();
        for (role, expr, span) in self.current_field_rules.drain(..) {
            rule_sites.push(RuleSite {
                field_name: field_name_str.clone(),
                role,
                expr,
                span,
            });
        }
        for span in self.current_field_exportable_spans.drain(..) {
            exportable_sites.push(ExportableSite {
                field_name: field_name_str.clone(),
                span,
            });
        }

        if field_annotations.is_empty() {
            if modifiers.is_empty() {
                Ok(FieldDefinition::new(field_name, field_type))
            } else {
                Ok(FieldDefinition::with_modifiers(
                    field_name, field_type, modifiers,
                ))
            }
        } else {
            Ok(FieldDefinition::with_annotations(
                field_name,
                field_type,
                modifiers,
                field_annotations,
            ))
        }
    }

    /// Parse zero or more field-level annotations (e.g., `@owner`, `@field_access(...)`).
    /// `field_type` is used by annotations that need to validate against the
    /// field's declared type (e.g. `@enum_colors` checks variant names).
    fn parse_field_annotations(
        &mut self,
        field_type: &FieldType,
    ) -> Result<Vec<FieldAnnotation>, DslError> {
        let mut annotations = Vec::new();
        while self.peek_token() == Some(&Token::At) && !self.is_schema_start(self.pos) {
            annotations.push(self.parse_field_annotation(field_type)?);
        }
        Ok(annotations)
    }

    /// Parse a single field-level annotation.
    fn parse_field_annotation(
        &mut self,
        field_type: &FieldType,
    ) -> Result<FieldAnnotation, DslError> {
        self.expect(&Token::At)?;
        let name_tok = self.expect_ident("field annotation name")?;
        match name_tok.text.as_str() {
            "renamed_from" => {
                self.expect(&Token::LParen)?;
                let value = self.expect_string_literal()?;
                let name = FieldName::new(unquote_string(&value.text)).map_err(|error| {
                    DslError::UnexpectedToken {
                        expected: "valid previous field name".into(),
                        found: error.to_string(),
                        span: value.span,
                    }
                })?;
                self.expect(&Token::RParen)?;
                Ok(FieldAnnotation::RenamedFrom { name })
            }
            "owner" => Ok(FieldAnnotation::Owner),
            "hidden" => Ok(FieldAnnotation::Hidden),
            "field_access" => {
                self.expect(&Token::LParen)?;
                let lists = self.parse_named_string_lists()?;
                self.expect(&Token::RParen)?;
                Ok(FieldAnnotation::FieldAccess {
                    read: extract_string_list(&lists, "read"),
                    write: extract_string_list(&lists, "write"),
                })
            }
            "widget" => {
                self.expect(&Token::LParen)?;
                let value_tok = self.expect_string_literal()?;
                let widget_text = unquote_string(&value_tok.text);
                let widget_type = WidgetType::from_str(&widget_text).map_err(|err| {
                    DslError::UnknownWidgetType {
                        value: err.value,
                        valid: err.valid,
                        span: value_tok.span.clone(),
                    }
                })?;
                self.expect(&Token::RParen)?;
                Ok(FieldAnnotation::Widget { widget_type })
            }
            "kanban_column" => Ok(FieldAnnotation::KanbanColumn),
            "list" => {
                self.expect(&Token::LParen)?;
                let hint_tok = self.expect_ident("list hint (primary|column|hidden)")?;
                let hint = ListHint::from_str(&hint_tok.text).map_err(|err| {
                    DslError::UnknownListHint {
                        value: err.value,
                        valid: err.valid,
                        span: hint_tok.span.clone(),
                    }
                })?;
                self.expect(&Token::RParen)?;
                Ok(FieldAnnotation::List { hint })
            }
            "enum_colors" => self.parse_enum_colors_annotation(field_type, name_tok.span),
            "format" => {
                self.expect(&Token::LParen)?;
                let value_tok = self.expect_string_literal()?;
                let format_text = unquote_string(&value_tok.text);
                let format_type = FormatType::from_str(&format_text).map_err(|err| {
                    DslError::UnknownFormatType {
                        value: err.value,
                        valid: err.valid,
                        span: value_tok.span.clone(),
                    }
                })?;
                self.expect(&Token::RParen)?;
                Ok(FieldAnnotation::Format { format_type })
            }
            "require" => {
                self.expect(&Token::LParen)?;
                let expr = self.read_cel_string_arg()?;
                self.expect(&Token::Comma)?;
                let message_tok = self.expect_string_literal()?;
                let message = unquote_string(&message_tok.text);
                self.expect(&Token::RParen)?;
                self.current_field_rules.push((
                    schema_forge_cel::RuleRole::Require,
                    expr.value.clone(),
                    expr.span,
                ));
                Ok(FieldAnnotation::Require {
                    expr: expr.value,
                    message,
                })
            }
            "compute" => {
                self.expect(&Token::LParen)?;
                let expr = self.read_cel_string_arg()?;
                self.expect(&Token::RParen)?;
                self.current_field_rules.push((
                    schema_forge_cel::RuleRole::Compute,
                    expr.value.clone(),
                    expr.span,
                ));
                Ok(FieldAnnotation::Compute { expr: expr.value })
            }
            "default" => {
                self.expect(&Token::LParen)?;
                let expr = self.read_cel_string_arg()?;
                self.expect(&Token::RParen)?;
                self.current_field_rules.push((
                    schema_forge_cel::RuleRole::Default,
                    expr.value.clone(),
                    expr.span,
                ));
                Ok(FieldAnnotation::Default { expr: expr.value })
            }
            "exportable" => {
                self.current_field_exportable_spans
                    .push(name_tok.span.clone());
                if self.peek_token() == Some(&Token::LParen) {
                    self.expect(&Token::LParen)?;
                    let key_tok = self.expect_ident("export flatten parameter (flatten)")?;
                    if key_tok.text != "flatten" {
                        return Err(DslError::UnexpectedToken {
                            expected: "'flatten'".to_string(),
                            found: format!("'{}'", key_tok.text),
                            span: key_tok.span,
                        });
                    }
                    self.expect(&Token::Colon)?;
                    let hint_tok = self.expect_ident("flatten hint (json)")?;
                    let flatten = ExportFlatten::from_str(&hint_tok.text).map_err(|()| {
                        DslError::UnknownExportFlatten {
                            value: hint_tok.text.clone(),
                            valid: VALID_EXPORT_FLATTEN,
                            span: hint_tok.span.clone(),
                        }
                    })?;
                    self.expect(&Token::RParen)?;
                    Ok(FieldAnnotation::Exportable {
                        flatten: Some(flatten),
                    })
                } else {
                    Ok(FieldAnnotation::Exportable { flatten: None })
                }
            }
            other => Err(DslError::UnknownAnnotation {
                name: other.to_string(),
                span: name_tok.span,
                on_field: true,
            }),
        }
    }

    /// Read one positional double-quoted string argument holding raw CEL source,
    /// then validate it syntactically with the owned CEL parser. On a CEL parse
    /// error, the error's intra-expression [`schema_forge_cel::Position`] is
    /// mapped to an absolute `line:column` in the DSL source so the diagnostic
    /// points *into* the offending expression.
    ///
    /// Returns the unquoted (raw) CEL source on success.
    fn read_cel_string_arg(&mut self) -> Result<CelArg, DslError> {
        let str_tok = self.expect_string_literal()?;
        let raw = unquote_string(&str_tok.text);
        if let Err(parse_err) = schema_forge_cel::parse(&raw) {
            // The string token's content begins one byte after the opening
            // quote. Map the CEL parser's byte offset (into the unescaped
            // content) back onto the raw token text, then resolve absolute
            // line/column from the full source.
            let cel_offset = parse_err.position().map(|p| p.offset).unwrap_or(0);
            let content_start = str_tok.span.start + 1;
            let abs_offset = map_content_offset_to_source(
                &self.source,
                content_start,
                str_tok.span.end.saturating_sub(1),
                cel_offset,
            );
            let (line, column) = line_col_at(&self.source, abs_offset);
            return Err(DslError::InvalidCelExpression {
                message: parse_err.message().to_string(),
                line,
                column,
                span: str_tok.span,
            });
        }
        Ok(CelArg {
            value: raw,
            span: str_tok.span.clone(),
        })
    }

    /// Parse `@enum_colors(variant: "color", ...)`. The opening `(` has not
    /// been consumed. `field_type` is the already-parsed field type used to
    /// validate that every key names a real enum variant.
    fn parse_enum_colors_annotation(
        &mut self,
        field_type: &FieldType,
        annotation_name_span: Span,
    ) -> Result<FieldAnnotation, DslError> {
        let variants: &[String] = match field_type {
            FieldType::Enum(v) => v.as_slice(),
            _ => {
                return Err(DslError::EnumColorsOnNonEnum {
                    span: annotation_name_span,
                });
            }
        };

        self.expect(&Token::LParen)?;
        let open_span = self.current_span();
        let params = self.parse_named_params()?;
        let close_span = self.current_span();
        self.expect(&Token::RParen)?;

        if params.is_empty() {
            return Err(DslError::EmptyEnumColors {
                span: Span::new(open_span.start, close_span.end),
            });
        }

        let mut colors = BTreeMap::new();
        let mut seen = HashSet::new();
        for (variant_name, color_token) in params {
            if !variants.iter().any(|v| v == &variant_name) {
                return Err(DslError::UnknownEnumColorsVariant {
                    variant: variant_name,
                    valid: variants.to_vec(),
                    span: annotation_name_span.clone(),
                });
            }
            if !seen.insert(variant_name.clone()) {
                return Err(DslError::DuplicateEnumColorsVariant {
                    variant: variant_name,
                    span: annotation_name_span.clone(),
                });
            }
            let color =
                EnumColor::from_str(&color_token).map_err(|err| DslError::UnknownEnumColor {
                    value: err.value,
                    valid: err.valid,
                    span: annotation_name_span.clone(),
                })?;
            colors.insert(variant_name, color);
        }

        Ok(FieldAnnotation::EnumColors { colors })
    }

    /// type_expr = relation_type | primitive_type ("[]")? | composite_type
    fn parse_type(&mut self) -> Result<FieldType, DslError> {
        match self.peek_token() {
            Some(Token::Arrow) => self.parse_relation_type(),
            Some(Token::Composite) => self.parse_composite_type(),
            Some(Token::Map) => self.parse_map_type(),
            _ => {
                let base_type = self.parse_primitive_type()?;
                // Check for array suffix []
                if self.peek_token() == Some(&Token::LBracket) {
                    self.advance(); // consume [
                    self.expect(&Token::RBracket)?;
                    Ok(FieldType::Array(Box::new(base_type)))
                } else {
                    Ok(base_type)
                }
            }
        }
    }

    /// primitive_type = "text" params? | "richtext" | "integer" params? | "float" params?
    ///                | "boolean" | "datetime" | "enum" "(" string_list ")" | "json"
    fn parse_primitive_type(&mut self) -> Result<FieldType, DslError> {
        let tok = self
            .advance()
            .ok_or_else(|| DslError::UnexpectedEndOfInput {
                expected: "type name".to_string(),
            })?;

        match tok.token {
            Token::Text => {
                let constraints = self.parse_text_params()?;
                Ok(FieldType::Text(constraints))
            }
            Token::RichText => Ok(FieldType::RichText),
            Token::Integer => {
                let constraints = self.parse_integer_params()?;
                Ok(FieldType::Integer(constraints))
            }
            Token::Float => {
                let constraints = self.parse_float_params()?;
                Ok(FieldType::Float(constraints))
            }
            Token::Boolean => Ok(FieldType::Boolean),
            Token::DateTime => Ok(FieldType::DateTime),
            Token::Duration => Ok(FieldType::Duration),
            Token::Bytes => {
                let constraints = self.parse_bytes_params()?;
                Ok(FieldType::Bytes(constraints))
            }
            Token::Enum => self.parse_enum_type(),
            Token::Json => Ok(FieldType::Json),
            Token::File => {
                let constraints = self.parse_file_params()?;
                Ok(FieldType::File(constraints))
            }
            Token::Ident => Err(DslError::UnknownType {
                name: tok.text,
                span: tok.span,
            }),
            _ => Err(DslError::UnexpectedToken {
                expected: format!("type name ({}, or ->)", TYPE_NAMES.join(", ")),
                found: format!("{} ('{}')", tok.token.description(), tok.text),
                span: tok.span,
            }),
        }
    }

    /// Parse optional text params: (max: N)
    fn parse_text_params(&mut self) -> Result<TextConstraints, DslError> {
        if self.peek_token() != Some(&Token::LParen) {
            return Ok(TextConstraints::unconstrained());
        }
        self.advance(); // consume (
        let params = self.parse_named_params()?;
        self.expect(&Token::RParen)?;

        let max_length = params
            .iter()
            .find(|(k, _)| k == "max")
            .map(|(_, v)| v.parse::<u32>())
            .transpose()
            .map_err(|_| {
                let span = self.current_span();
                DslError::InvalidIntegerLiteral {
                    text: "max parameter".to_string(),
                    span,
                }
            })?;

        Ok(match max_length {
            Some(max) => TextConstraints::with_max_length(max),
            None => TextConstraints::unconstrained(),
        })
    }

    /// Parse optional bytes params: `(max: N)` where `N` is the maximum byte length.
    fn parse_bytes_params(&mut self) -> Result<BytesConstraints, DslError> {
        if self.peek_token() != Some(&Token::LParen) {
            return Ok(BytesConstraints::unconstrained());
        }
        self.advance(); // consume (
        let params = self.parse_named_params()?;
        self.expect(&Token::RParen)?;

        let max_size = params
            .iter()
            .find(|(k, _)| k == "max")
            .map(|(_, v)| v.parse::<usize>())
            .transpose()
            .map_err(|_| {
                let span = self.current_span();
                DslError::InvalidIntegerLiteral {
                    text: "max parameter".to_string(),
                    span,
                }
            })?;

        Ok(match max_size {
            Some(max) => BytesConstraints::with_max_size(max),
            None => BytesConstraints::unconstrained(),
        })
    }

    /// Parse optional integer params: (min: N, max: M)
    fn parse_integer_params(&mut self) -> Result<IntegerConstraints, DslError> {
        if self.peek_token() != Some(&Token::LParen) {
            return Ok(IntegerConstraints::unconstrained());
        }
        let paren_span = self.current_span();
        self.advance(); // consume (
        let params = self.parse_named_params()?;
        self.expect(&Token::RParen)?;

        let min_val = extract_i64_param(&params, "min", &paren_span)?;
        let max_val = extract_i64_param(&params, "max", &paren_span)?;

        match (min_val, max_val) {
            (Some(min), Some(max)) => {
                if min > max {
                    Err(DslError::InvalidIntegerRange {
                        min,
                        max,
                        span: paren_span,
                    })
                } else {
                    Ok(IntegerConstraints::with_range(min, max).map_err(|e| {
                        DslError::CoreSchemaError {
                            source: e,
                            span: paren_span,
                        }
                    })?)
                }
            }
            (Some(min), None) => Ok(IntegerConstraints::with_min(min)),
            (None, Some(max)) => Ok(IntegerConstraints::with_max(max)),
            (None, None) => Ok(IntegerConstraints::unconstrained()),
        }
    }

    /// Parse optional float params: (precision: N)
    fn parse_float_params(&mut self) -> Result<FloatConstraints, DslError> {
        if self.peek_token() != Some(&Token::LParen) {
            return Ok(FloatConstraints::unconstrained());
        }
        self.advance(); // consume (
        let params = self.parse_named_params()?;
        self.expect(&Token::RParen)?;

        let precision = params
            .iter()
            .find(|(k, _)| k == "precision")
            .map(|(_, v)| v.parse::<u32>())
            .transpose()
            .map_err(|_| {
                let span = self.current_span();
                DslError::InvalidIntegerLiteral {
                    text: "precision parameter".to_string(),
                    span,
                }
            })?;

        Ok(match precision {
            Some(p) => FloatConstraints::with_precision(p),
            None => FloatConstraints::unconstrained(),
        })
    }

    /// Parse file params: `(bucket: "...", max_size: <int|"<N><SIZE_SUFFIX>">, mime: [...], access: "presigned"|"proxied")`.
    ///
    /// `bucket`, `max_size`, and `mime` are required. `access` defaults to `presigned`.
    fn parse_file_params(&mut self) -> Result<FileConstraints, DslError> {
        let paren_span = self.current_span();
        self.expect(&Token::LParen)?;

        let mut bucket: Option<String> = None;
        let mut max_size: Option<u64> = None;
        let mut mime: Option<Vec<MimePattern>> = None;
        let mut access: Option<FileAccess> = None;

        if self.peek_token() != Some(&Token::RParen) {
            loop {
                let key_tok = self.expect_ident("file parameter name")?;
                self.expect(&Token::Colon)?;
                let key = key_tok.text.clone();
                let key_span = key_tok.span.clone();

                match key.as_str() {
                    "bucket" => {
                        let tok = self.expect_string_literal()?;
                        bucket = Some(unquote_string(&tok.text));
                    }
                    "max_size" => {
                        let tok = self
                            .advance()
                            .ok_or_else(|| DslError::UnexpectedEndOfInput {
                                expected: "integer or string size literal".to_string(),
                            })?;
                        let (raw, tok_span) = match tok.token {
                            Token::IntegerLiteral => (tok.text.clone(), tok.span.clone()),
                            Token::StringLiteral => (unquote_string(&tok.text), tok.span.clone()),
                            _ => {
                                return Err(DslError::UnexpectedToken {
                                    expected: "integer or string size literal".to_string(),
                                    found: format!("{} ('{}')", tok.token.description(), tok.text),
                                    span: tok.span,
                                });
                            }
                        };
                        let bytes = parse_size_literal(&raw).ok_or_else(|| {
                            DslError::InvalidSizeLiteral {
                                text: raw.clone(),
                                span: tok_span,
                            }
                        })?;
                        max_size = Some(bytes);
                    }
                    "mime" => {
                        let items = self.parse_string_list()?;
                        if items.is_empty() {
                            return Err(DslError::InvalidFileParam {
                                message: "mime list must not be empty".to_string(),
                                span: key_span,
                            });
                        }
                        let patterns = items
                            .into_iter()
                            .map(|s| {
                                MimePattern::parse(&s).map_err(|e| DslError::CoreSchemaError {
                                    source: e,
                                    span: key_span.clone(),
                                })
                            })
                            .collect::<Result<Vec<_>, _>>()?;
                        mime = Some(patterns);
                    }
                    "access" => {
                        let tok = self.expect_string_literal()?;
                        let raw = unquote_string(&tok.text);
                        let a = FileAccess::from_str(&raw).map_err(|()| {
                            DslError::InvalidFileParam {
                                message: format!(
                                    "access must be \"presigned\" or \"proxied\", got \"{raw}\""
                                ),
                                span: tok.span.clone(),
                            }
                        })?;
                        access = Some(a);
                    }
                    _ => {
                        return Err(DslError::InvalidFileParam {
                            message: format!(
                                "unknown file parameter \"{key}\" (expected bucket, max_size, mime, access)"
                            ),
                            span: key_span,
                        });
                    }
                }

                if self.peek_token() == Some(&Token::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
        }

        self.expect(&Token::RParen)?;

        let bucket = bucket.ok_or_else(|| DslError::InvalidFileParam {
            message: "file requires `bucket` parameter".to_string(),
            span: paren_span.clone(),
        })?;
        if bucket.is_empty() {
            return Err(DslError::InvalidFileParam {
                message: "file bucket must not be empty".to_string(),
                span: paren_span.clone(),
            });
        }
        let max_size_bytes = max_size.ok_or_else(|| DslError::InvalidFileParam {
            message: "file requires `max_size` parameter".to_string(),
            span: paren_span.clone(),
        })?;
        if max_size_bytes == 0 {
            return Err(DslError::InvalidFileParam {
                message: "file max_size must be greater than zero".to_string(),
                span: paren_span.clone(),
            });
        }
        let mime_allowlist = mime.ok_or_else(|| DslError::InvalidFileParam {
            message: "file requires `mime` parameter".to_string(),
            span: paren_span,
        })?;
        let access = access.unwrap_or_default();

        Ok(FileConstraints {
            bucket,
            max_size_bytes,
            mime_allowlist,
            access,
        })
    }

    /// Parse named parameters: key: value, key: value, ...
    /// Values are collected as raw strings.
    fn parse_named_params(&mut self) -> Result<Vec<(String, String)>, DslError> {
        let mut params = Vec::new();

        // Handle empty params
        if self.peek_token() == Some(&Token::RParen) {
            return Ok(params);
        }

        loop {
            let key_tok = self.expect_ident("parameter name")?;
            self.expect(&Token::Colon)?;

            let value_tok = self
                .advance()
                .ok_or_else(|| DslError::UnexpectedEndOfInput {
                    expected: "parameter value".to_string(),
                })?;

            let value_str = match value_tok.token {
                Token::IntegerLiteral | Token::FloatLiteral | Token::Ident => {
                    value_tok.text.clone()
                }
                Token::StringLiteral => unquote_string(&value_tok.text),
                Token::True => "true".to_string(),
                Token::False => "false".to_string(),
                _ => {
                    return Err(DslError::UnexpectedToken {
                        expected: "parameter value".to_string(),
                        found: format!("{} ('{}')", value_tok.token.description(), value_tok.text),
                        span: value_tok.span,
                    });
                }
            };

            params.push((key_tok.text.clone(), value_str));

            // Check for comma-separated continuation
            if self.peek_token() == Some(&Token::Comma) {
                self.advance();
            } else {
                break;
            }
        }

        Ok(params)
    }

    /// enum_type = "enum" "(" string_list ")"
    /// The "enum" keyword has already been consumed.
    fn parse_enum_type(&mut self) -> Result<FieldType, DslError> {
        let paren_span = self.current_span();
        self.expect(&Token::LParen)?;

        let mut variants = Vec::new();
        let mut seen = HashSet::new();

        if self.peek_token() == Some(&Token::RParen) {
            let close = self.advance().unwrap();
            return Err(DslError::EmptyEnumVariants {
                span: Span::new(paren_span.start, close.span.end),
            });
        }

        loop {
            let str_tok = self.expect_string_literal()?;
            let variant = unquote_string(&str_tok.text);

            if !seen.insert(variant.clone()) {
                return Err(DslError::DuplicateEnumVariant {
                    variant,
                    span: str_tok.span,
                });
            }

            variants.push(variant);

            if self.peek_token() == Some(&Token::Comma) {
                self.advance();
            } else {
                break;
            }
        }

        self.expect(&Token::RParen)?;

        let enum_variants = EnumVariants::new(variants).map_err(|e| DslError::CoreSchemaError {
            source: e,
            span: paren_span,
        })?;

        Ok(FieldType::Enum(enum_variants))
    }

    /// relation_type = "->" IDENT ("[]")?
    fn parse_relation_type(&mut self) -> Result<FieldType, DslError> {
        self.expect(&Token::Arrow)?;
        let target_tok = self.expect_ident("relation target schema name")?;
        let target =
            SchemaName::new(&target_tok.text).map_err(|_| DslError::InvalidSchemaName {
                name: target_tok.text.clone(),
                span: target_tok.span.clone(),
            })?;

        let cardinality = if self.peek_token() == Some(&Token::LBracket) {
            self.advance(); // [
            self.expect(&Token::RBracket)?;
            Cardinality::Many
        } else {
            Cardinality::One
        };

        Ok(FieldType::Relation {
            target,
            cardinality,
        })
    }

    /// composite_type = "composite" "{" field_def* "}"
    fn parse_composite_type(&mut self) -> Result<FieldType, DslError> {
        self.expect(&Token::Composite)?;
        self.expect(&Token::LBrace)?;

        // Composite sub-fields are not top-level schema fields; rule annotations
        // inside a composite are collected into a throwaway buffer (the #104
        // type-check pass keys on top-level schema field names).
        let mut composite_rule_sites: Vec<RuleSite> = Vec::new();
        let mut composite_exportable_sites: Vec<ExportableSite> = Vec::new();
        let (fields, field_spans) =
            self.parse_fields(&mut composite_rule_sites, &mut composite_exportable_sites);

        // `@exportable` is a top-level field opt-in; a composite sub-field cannot
        // carry it (the whole composite is exported as a single value). Reject it
        // rather than silently dropping the gate, which would be fail-open.
        if let Some(site) = composite_exportable_sites.first() {
            let (line, column) = line_col_at(&self.source, site.span.start);
            return Err(DslError::ExportableWithoutExport {
                field: site.field_name.clone(),
                schema: "<composite>".to_string(),
                line,
                column,
                span: site.span.clone(),
            });
        }

        self.expect(&Token::RBrace)?;

        // Validate no duplicate field names within composite
        self.check_duplicate_fields(&fields, &field_spans);

        Ok(FieldType::Composite(fields))
    }

    /// map_type = "map" "<" type_expr "," type_expr ">"
    ///
    /// The key type is parsed for forward-compatibility but constrained to
    /// `string`: a non-`string` key is rejected with [`DslError::MapKeyNotString`]
    /// because JSON/JSONB/object storage is uniformly string-keyed and a
    /// non-string key cannot round-trip without lossy string key-encoding.
    fn parse_map_type(&mut self) -> Result<FieldType, DslError> {
        self.expect(&Token::Map)?;
        let open_span = self.current_span();
        self.expect(&Token::Lt)?;
        let key = self.parse_type()?;
        if !matches!(key, FieldType::Text(_)) {
            return Err(DslError::MapKeyNotString {
                found: describe_field_type_for_error(&key),
                span: open_span,
            });
        }
        self.expect(&Token::Comma)?;
        let value = self.parse_type()?;
        self.expect(&Token::Gt)?;
        Ok(FieldType::Map {
            key: Box::new(key),
            value: Box::new(value),
        })
    }

    /// modifier* (zero or more trailing modifiers)
    fn parse_modifiers(&mut self, field_type: &FieldType) -> Result<Vec<FieldModifier>, DslError> {
        let mut modifiers = Vec::new();

        loop {
            match self.peek_token() {
                Some(Token::Required) => {
                    self.advance();
                    modifiers.push(FieldModifier::Required);
                }
                Some(Token::Indexed) => {
                    self.advance();
                    modifiers.push(FieldModifier::Indexed);
                }
                Some(Token::Unique) => {
                    let span = self.current_span();
                    self.advance();
                    if !field_type_supports_unique(field_type) {
                        return Err(DslError::UniqueOnUnsupportedType {
                            field_type: describe_field_type_for_error(field_type),
                            span,
                        });
                    }
                    modifiers.push(FieldModifier::Unique);
                }
                Some(Token::Default) => {
                    self.advance();
                    let default_value = self.parse_default_value()?;
                    modifiers.push(FieldModifier::Default {
                        value: default_value,
                    });
                }
                _ => break,
            }
        }

        Ok(modifiers)
    }

    /// Parse a default value: "default" already consumed, expects "(" literal ")"
    fn parse_default_value(&mut self) -> Result<DefaultValue, DslError> {
        self.expect(&Token::LParen)?;

        let tok = self
            .advance()
            .ok_or_else(|| DslError::UnexpectedEndOfInput {
                expected: "default value".to_string(),
            })?;

        let value = match tok.token {
            Token::StringLiteral => DefaultValue::String(unquote_string(&tok.text)),
            Token::IntegerLiteral => {
                let n = parse_i64(&tok.text, &tok.span)?;
                DefaultValue::Integer(n)
            }
            Token::FloatLiteral => {
                DefaultValue::float(&tok.text).map_err(|e| DslError::CoreSchemaError {
                    source: e,
                    span: tok.span.clone(),
                })?
            }
            Token::True => DefaultValue::Boolean(true),
            Token::False => DefaultValue::Boolean(false),
            _ => {
                return Err(DslError::UnexpectedToken {
                    expected: "default value (string, integer, float, or boolean)".to_string(),
                    found: format!("{} ('{}')", tok.token.description(), tok.text),
                    span: tok.span,
                });
            }
        };

        self.expect(&Token::RParen)?;
        Ok(value)
    }

    // -- Token expectation helpers --

    fn expect_ident(&mut self, context: &str) -> Result<SpannedToken, DslError> {
        match self.advance() {
            Some(st) if st.token == Token::Ident => Ok(st),
            // Also accept keywords that can appear as identifiers in certain contexts
            // (e.g., "max", "min", "precision" as parameter names, or schema field names
            // that happen to share keyword names)
            Some(st) if is_contextual_ident(&st.token) => Ok(st),
            Some(st) => Err(DslError::UnexpectedToken {
                expected: context.to_string(),
                found: format!("{} ('{}')", st.token.description(), st.text),
                span: st.span,
            }),
            None => Err(DslError::UnexpectedEndOfInput {
                expected: context.to_string(),
            }),
        }
    }

    fn expect_string_literal(&mut self) -> Result<SpannedToken, DslError> {
        match self.advance() {
            Some(st) if st.token == Token::StringLiteral => Ok(st),
            Some(st) => Err(DslError::UnexpectedToken {
                expected: "string literal".to_string(),
                found: format!("{} ('{}')", st.token.description(), st.text),
                span: st.span,
            }),
            None => Err(DslError::UnexpectedEndOfInput {
                expected: "string literal".to_string(),
            }),
        }
    }

    fn expect_integer_literal(&mut self) -> Result<SpannedToken, DslError> {
        match self.advance() {
            Some(st) if st.token == Token::IntegerLiteral => Ok(st),
            Some(st) => Err(DslError::UnexpectedToken {
                expected: "integer literal".to_string(),
                found: format!("{} ('{}')", st.token.description(), st.text),
                span: st.span,
            }),
            None => Err(DslError::UnexpectedEndOfInput {
                expected: "integer literal".to_string(),
            }),
        }
    }

    fn expect_bool_literal(&mut self) -> Result<bool, DslError> {
        match self.advance() {
            Some(st) if st.token == Token::True => Ok(true),
            Some(st) if st.token == Token::False => Ok(false),
            Some(st) => Err(DslError::UnexpectedToken {
                expected: "boolean literal (true or false)".to_string(),
                found: format!("{} ('{}')", st.token.description(), st.text),
                span: st.span,
            }),
            None => Err(DslError::UnexpectedEndOfInput {
                expected: "boolean literal (true or false)".to_string(),
            }),
        }
    }

    fn expect_triple_string_literal(&mut self) -> Result<SpannedToken, DslError> {
        match self.advance() {
            Some(st) if st.token == Token::TripleStringLiteral => Ok(st),
            Some(st) => Err(DslError::UnexpectedToken {
                expected: "triple-quoted string literal".to_string(),
                found: format!("{} ('{}')", st.token.description(), st.text),
                span: st.span,
            }),
            None => Err(DslError::UnexpectedEndOfInput {
                expected: "triple-quoted string literal".to_string(),
            }),
        }
    }
}

/// Tokens that can appear as identifiers in parameter-name contexts.
/// For example, `max`, `min`, `precision`, `version`, `display` are keywords
/// in certain contexts but valid as parameter keys or field names too.
fn is_contextual_ident(token: &Token) -> bool {
    matches!(
        token,
        Token::Text
            | Token::Integer
            | Token::Float
            | Token::Boolean
            | Token::DateTime
            | Token::Duration
            | Token::Bytes
            | Token::Json
            | Token::Default
            | Token::Required
            | Token::Indexed
            | Token::Unique
            | Token::Schema
    )
}

/// Returns `true` when a `unique` modifier is meaningful on this field type.
///
/// Disallowed:
/// - `richtext`, `json`, `composite`: large/structured payloads where
///   uniqueness has no clear semantics and most DBs cannot index them.
/// - `boolean`: uniqueness would cap rows at two — almost always a bug.
/// - `array`: multi-valued; SQL uniqueness on the array as a whole is
///   rarely what users want.
/// - `relation`: relations are pointers; for 1:1 enforcement prefer schema-
///   level modeling.
/// - `file`: identified by storage key, not by value.
fn field_type_supports_unique(ft: &FieldType) -> bool {
    matches!(
        ft,
        FieldType::Text(_)
            | FieldType::Integer(_)
            | FieldType::Float(_)
            | FieldType::DateTime
            | FieldType::Duration
            | FieldType::Enum(_)
    )
}

/// Short human-readable label for the disallowed-type diagnostic.
fn describe_field_type_for_error(ft: &FieldType) -> String {
    match ft {
        FieldType::Text(_) => "text".to_string(),
        FieldType::RichText => "richtext".to_string(),
        FieldType::Integer(_) => "integer".to_string(),
        FieldType::Float(_) => "float".to_string(),
        FieldType::Boolean => "boolean".to_string(),
        FieldType::DateTime => "datetime".to_string(),
        FieldType::Duration => "duration".to_string(),
        FieldType::Bytes(_) => "bytes".to_string(),
        FieldType::Enum(_) => "enum".to_string(),
        FieldType::Json => "json".to_string(),
        FieldType::Relation { .. } => "relation".to_string(),
        FieldType::Array(_) => "array".to_string(),
        FieldType::Composite(_) => "composite".to_string(),
        FieldType::Map { .. } => "map".to_string(),
        FieldType::File(_) => "file".to_string(),
        // FieldType is #[non_exhaustive]; any future variant is by default
        // not unique-able until explicitly added to `field_type_supports_unique`.
        _ => "unsupported".to_string(),
    }
}

/// Strip the surrounding `"""` delimiters from a triple-quoted string literal.
/// No escape processing — the body is returned verbatim, preserving newlines
/// and embedded double quotes (up to two in a row).
fn unquote_triple_string(s: &str) -> String {
    debug_assert!(s.starts_with("\"\"\"") && s.ends_with("\"\"\"") && s.len() >= 6);
    s[3..s.len() - 3].to_string()
}

/// Remove surrounding quotes from a string literal and handle escape sequences.
fn unquote_string(s: &str) -> String {
    let inner = &s[1..s.len() - 1];
    let mut result = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => result.push('\n'),
                Some('t') => result.push('\t'),
                Some('r') => result.push('\r'),
                Some('\\') => result.push('\\'),
                Some('"') => result.push('"'),
                Some(other) => {
                    result.push('\\');
                    result.push(other);
                }
                None => result.push('\\'),
            }
        } else {
            result.push(c);
        }
    }
    result
}

/// Parses a size literal to bytes. Accepts:
///
/// - A bare integer (treated as bytes): `25000000`
/// - An integer followed by a unit suffix: `25MB`, `500KB`, `1GB`, `4096B`
/// - Case-insensitive suffix; optional `B` (e.g. `25M` == `25MB`); `KiB`/`MiB` accepted
///
/// Suffix values are base-1024 (KiB-style) because object-storage tooling
/// consistently uses that convention for size thresholds.
fn parse_size_literal(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(n) = s.parse::<u64>() {
        return Some(n);
    }
    let split_at = s.find(|c: char| c.is_ascii_alphabetic())?;
    if split_at == 0 {
        return None;
    }
    let (num_part, suffix) = s.split_at(split_at);
    let n: u64 = num_part.trim().parse().ok()?;
    let mult: u64 = match suffix.trim().to_ascii_uppercase().as_str() {
        "B" => 1,
        "K" | "KB" | "KIB" => 1024,
        "M" | "MB" | "MIB" => 1024u64.pow(2),
        "G" | "GB" | "GIB" => 1024u64.pow(3),
        "T" | "TB" | "TIB" => 1024u64.pow(4),
        _ => return None,
    };
    n.checked_mul(mult)
}

/// A validated CEL string argument: the raw (unescaped) expression source and
/// the source span of the string literal that held it.
struct CelArg {
    value: String,
    span: Span,
}

/// Map a byte offset into a string literal's *unescaped content* back to a byte
/// offset in the full source text.
///
/// `content_start`..`content_end` is the byte range of the literal's content in
/// `source` (i.e. between the surrounding quotes). `content_offset` is a byte
/// offset into the unescaped content (as produced by `unquote_string`). Because
/// a `\"` or `\\` escape occupies two source bytes but one content byte, we walk
/// the raw content and advance the content counter by one per logical char,
/// while advancing the source position by the actual byte width of each escape.
///
/// If `content_offset` lands at or beyond the end of the content (e.g. an EOF
/// error from the CEL parser), the offset clamps to `content_end`.
fn map_content_offset_to_source(
    source: &str,
    content_start: usize,
    content_end: usize,
    content_offset: usize,
) -> usize {
    if content_start >= source.len() || content_start > content_end {
        return content_start.min(source.len());
    }
    let raw_content = &source[content_start..content_end.min(source.len())];
    let mut content_pos = 0usize;
    let mut chars = raw_content.char_indices().peekable();
    while let Some((byte_idx, c)) = chars.next() {
        if content_pos >= content_offset {
            return content_start + byte_idx;
        }
        if c == '\\' {
            // Consume the escaped character too; both raw bytes collapse to one
            // content char.
            chars.next();
        }
        content_pos += 1;
    }
    content_end.min(source.len())
}

/// Resolve a 0-based byte `offset` into `source` to a 1-based `(line, column)`,
/// where the column is counted in Unicode scalar values (chars), matching the
/// CEL engine's column convention.
pub fn line_col_at(source: &str, offset: usize) -> (usize, usize) {
    let clamped = offset.min(source.len());
    let mut line = 1usize;
    let mut column = 1usize;
    for (idx, c) in source.char_indices() {
        if idx >= clamped {
            break;
        }
        if c == '\n' {
            line += 1;
            column = 1;
        } else {
            column += 1;
        }
    }
    (line, column)
}

fn parse_i64(text: &str, span: &Span) -> Result<i64, DslError> {
    text.parse::<i64>()
        .map_err(|_| DslError::InvalidIntegerLiteral {
            text: text.to_string(),
            span: span.clone(),
        })
}

fn extract_string_list(lists: &[(String, Vec<String>)], key: &str) -> Vec<String> {
    lists
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.clone())
        .unwrap_or_default()
}

fn extract_optional_string(scalars: &[(String, String)], key: &str) -> Option<String> {
    scalars
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.clone())
}

fn extract_i64_param(
    params: &[(String, String)],
    key: &str,
    span: &Span,
) -> Result<Option<i64>, DslError> {
    params
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| {
            v.parse::<i64>()
                .map_err(|_| DslError::InvalidIntegerLiteral {
                    text: v.clone(),
                    span: span.clone(),
                })
        })
        .transpose()
}

/// Parse DSL source text into a list of schema definitions.
///
/// # Errors
///
/// Returns a list of `DslError` values if any parsing or validation errors
/// occur. The parser attempts to recover from errors and report multiple
/// issues where possible.
#[instrument(skip(source), fields(source_len = source.len()))]
pub fn parse(source: &str) -> Result<Vec<SchemaDefinition>, Vec<DslError>> {
    let tokens = crate::lexer::tokenize(source)?;
    Parser::new(tokens, source).parse_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    // -- Helper --
    fn parse_one(source: &str) -> SchemaDefinition {
        let schemas = parse(source).expect("parse should succeed");
        assert_eq!(schemas.len(), 1, "expected exactly one schema");
        schemas.into_iter().next().unwrap()
    }

    // -- Basic schema parsing --

    #[test]
    fn parse_minimal_schema() {
        let schema = parse_one("schema Contact { name: text }");
        assert_eq!(schema.name.as_str(), "Contact");
        assert_eq!(schema.fields.len(), 1);
        assert_eq!(schema.fields[0].name.as_str(), "name");
        assert!(matches!(schema.fields[0].field_type, FieldType::Text(_)));
    }

    #[test]
    fn parse_multiple_fields() {
        let schema = parse_one(
            "schema Contact {
                name: text
                email: text
                active: boolean
            }",
        );
        assert_eq!(schema.fields.len(), 3);
    }

    #[test]
    fn parse_text_with_max() {
        let schema = parse_one("schema S { name: text(max: 255) }");
        match &schema.fields[0].field_type {
            FieldType::Text(c) => assert_eq!(c.max_length, Some(255)),
            other => panic!("expected Text, got {other:?}"),
        }
    }

    #[test]
    fn parse_text_no_params() {
        let schema = parse_one("schema S { name: text }");
        match &schema.fields[0].field_type {
            FieldType::Text(c) => assert_eq!(c.max_length, None),
            other => panic!("expected Text, got {other:?}"),
        }
    }

    #[test]
    fn parse_integer_with_range() {
        let schema = parse_one("schema S { score: integer(min: 0, max: 100) }");
        match &schema.fields[0].field_type {
            FieldType::Integer(c) => {
                assert_eq!(c.min, Some(0));
                assert_eq!(c.max, Some(100));
            }
            other => panic!("expected Integer, got {other:?}"),
        }
    }

    #[test]
    fn parse_integer_with_min_only() {
        let schema = parse_one("schema S { count: integer(min: 1) }");
        match &schema.fields[0].field_type {
            FieldType::Integer(c) => {
                assert_eq!(c.min, Some(1));
                assert_eq!(c.max, None);
            }
            other => panic!("expected Integer, got {other:?}"),
        }
    }

    #[test]
    fn parse_float_with_precision() {
        let schema = parse_one("schema S { price: float(precision: 2) }");
        match &schema.fields[0].field_type {
            FieldType::Float(c) => assert_eq!(c.precision, Some(2)),
            other => panic!("expected Float, got {other:?}"),
        }
    }

    #[test]
    fn parse_boolean() {
        let schema = parse_one("schema S { active: boolean }");
        assert!(matches!(schema.fields[0].field_type, FieldType::Boolean));
    }

    #[test]
    fn parse_datetime() {
        let schema = parse_one("schema S { created: datetime }");
        assert!(matches!(schema.fields[0].field_type, FieldType::DateTime));
    }

    #[test]
    fn parse_duration() {
        let schema = parse_one("schema S { retention: duration }");
        assert!(matches!(schema.fields[0].field_type, FieldType::Duration));
    }

    #[test]
    fn parse_bytes() {
        let schema = parse_one("schema S { sig: bytes }");
        assert_eq!(
            schema.fields[0].field_type,
            FieldType::Bytes(BytesConstraints::unconstrained())
        );
    }

    #[test]
    fn parse_bytes_with_max() {
        let schema = parse_one("schema S { sig: bytes(max: 1024) }");
        assert_eq!(
            schema.fields[0].field_type,
            FieldType::Bytes(BytesConstraints::with_max_size(1024))
        );
    }

    #[test]
    fn parse_richtext() {
        let schema = parse_one("schema S { body: richtext }");
        assert!(matches!(schema.fields[0].field_type, FieldType::RichText));
    }

    // -- Maps --

    #[test]
    fn parse_map_string_integer() {
        // `text` is the DSL's string type; `map<text, V>` is the supported form.
        let schema = parse_one("schema S { labels: map<text, integer> }");
        match &schema.fields[0].field_type {
            FieldType::Map { key, value } => {
                assert!(matches!(key.as_ref(), FieldType::Text(_)));
                assert!(matches!(value.as_ref(), FieldType::Integer(_)));
            }
            other => panic!("expected Map, got {other:?}"),
        }
    }

    #[test]
    fn parse_map_string_text() {
        let schema = parse_one("schema S { meta: map<text, text> }");
        match &schema.fields[0].field_type {
            FieldType::Map { key, value } => {
                assert!(matches!(key.as_ref(), FieldType::Text(_)));
                assert!(matches!(value.as_ref(), FieldType::Text(_)));
            }
            other => panic!("expected Map, got {other:?}"),
        }
    }

    #[test]
    fn parse_map_of_arrays() {
        // The value type may itself be a compound type.
        let schema = parse_one("schema S { buckets: map<text, integer[]> }");
        match &schema.fields[0].field_type {
            FieldType::Map { value, .. } => match value.as_ref() {
                FieldType::Array(inner) => {
                    assert!(matches!(inner.as_ref(), FieldType::Integer(_)));
                }
                other => panic!("expected Array value, got {other:?}"),
            },
            other => panic!("expected Map, got {other:?}"),
        }
    }

    #[test]
    fn parse_map_rejects_non_string_key() {
        let err = parse("schema S { labels: map<integer, text> }").unwrap_err();
        assert!(
            err.iter().any(
                |e| matches!(e, DslError::MapKeyNotString { found, .. } if found == "integer")
            ),
            "expected MapKeyNotString, got {err:?}"
        );
    }

    #[test]
    fn parse_json() {
        let schema = parse_one("schema S { data: json }");
        assert!(matches!(schema.fields[0].field_type, FieldType::Json));
    }

    // -- Enum --

    #[test]
    fn parse_enum() {
        let schema = parse_one(r#"schema S { status: enum("active", "inactive", "pending") }"#);
        match &schema.fields[0].field_type {
            FieldType::Enum(variants) => {
                assert_eq!(variants.as_slice(), &["active", "inactive", "pending"]);
            }
            other => panic!("expected Enum, got {other:?}"),
        }
    }

    #[test]
    fn parse_enum_single_variant() {
        let schema = parse_one(r#"schema S { kind: enum("only") }"#);
        match &schema.fields[0].field_type {
            FieldType::Enum(variants) => {
                assert_eq!(variants.len(), 1);
            }
            other => panic!("expected Enum, got {other:?}"),
        }
    }

    // -- Relations --

    #[test]
    fn parse_relation_one() {
        let schema = parse_one("schema S { company: -> Company }");
        match &schema.fields[0].field_type {
            FieldType::Relation {
                target,
                cardinality,
            } => {
                assert_eq!(target.as_str(), "Company");
                assert_eq!(*cardinality, Cardinality::One);
            }
            other => panic!("expected Relation, got {other:?}"),
        }
    }

    #[test]
    fn parse_relation_many() {
        let schema = parse_one("schema S { contacts: -> Contact[] }");
        match &schema.fields[0].field_type {
            FieldType::Relation {
                target,
                cardinality,
            } => {
                assert_eq!(target.as_str(), "Contact");
                assert_eq!(*cardinality, Cardinality::Many);
            }
            other => panic!("expected Relation, got {other:?}"),
        }
    }

    // -- Arrays --

    #[test]
    fn parse_text_array() {
        let schema = parse_one("schema S { tags: text[] }");
        match &schema.fields[0].field_type {
            FieldType::Array(inner) => {
                assert!(matches!(inner.as_ref(), FieldType::Text(_)));
            }
            other => panic!("expected Array, got {other:?}"),
        }
    }

    #[test]
    fn parse_integer_array() {
        let schema = parse_one("schema S { scores: integer[] }");
        match &schema.fields[0].field_type {
            FieldType::Array(inner) => {
                assert!(matches!(inner.as_ref(), FieldType::Integer(_)));
            }
            other => panic!("expected Array, got {other:?}"),
        }
    }

    // -- Composites --

    #[test]
    fn parse_composite() {
        let schema = parse_one(
            "schema S {
                address: composite {
                    street: text
                    city: text required
                    zip: text(max: 10)
                }
            }",
        );
        match &schema.fields[0].field_type {
            FieldType::Composite(fields) => {
                assert_eq!(fields.len(), 3);
                assert_eq!(fields[0].name.as_str(), "street");
                assert_eq!(fields[1].name.as_str(), "city");
                assert!(fields[1].is_required());
                assert_eq!(fields[2].name.as_str(), "zip");
            }
            other => panic!("expected Composite, got {other:?}"),
        }
    }

    // -- Modifiers --

    #[test]
    fn parse_required() {
        let schema = parse_one("schema S { name: text required }");
        assert!(schema.fields[0].is_required());
    }

    #[test]
    fn parse_indexed() {
        let schema = parse_one("schema S { email: text indexed }");
        assert!(schema.fields[0].is_indexed());
    }

    #[test]
    fn parse_multiple_modifiers() {
        let schema = parse_one("schema S { email: text required indexed }");
        assert!(schema.fields[0].is_required());
        assert!(schema.fields[0].is_indexed());
    }

    #[test]
    fn parse_unique() {
        let schema = parse_one("schema S { email: text unique }");
        assert!(schema.fields[0].is_unique());
    }

    #[test]
    fn parse_unique_combined() {
        let schema = parse_one("schema S { email: text required unique indexed }");
        assert!(schema.fields[0].is_required());
        assert!(schema.fields[0].is_unique());
        assert!(schema.fields[0].is_indexed());
    }

    #[test]
    fn parse_unique_rejects_boolean() {
        let err = parse("schema S { active: boolean unique }").unwrap_err();
        let msg = format!("{:?}", err);
        assert!(
            msg.contains("UniqueOnUnsupportedType"),
            "expected UniqueOnUnsupportedType, got {msg}"
        );
    }

    #[test]
    fn parse_unique_rejects_json() {
        let err = parse("schema S { meta: json unique }").unwrap_err();
        let msg = format!("{:?}", err);
        assert!(msg.contains("UniqueOnUnsupportedType"));
    }

    #[test]
    fn parse_unique_rejects_array() {
        let err = parse("schema S { tags: text[] unique }").unwrap_err();
        let msg = format!("{:?}", err);
        assert!(msg.contains("UniqueOnUnsupportedType"));
    }

    #[test]
    fn parse_unique_allowed_on_enum() {
        let schema = parse_one(r#"schema S { status: enum("a", "b", "c") unique }"#);
        assert!(schema.fields[0].is_unique());
    }

    #[test]
    fn parse_unique_allowed_on_integer() {
        let schema = parse_one("schema S { ref_id: integer unique }");
        assert!(schema.fields[0].is_unique());
    }

    #[test]
    fn parse_default_string() {
        let schema = parse_one(r#"schema S { status: text default("active") }"#);
        let mods = &schema.fields[0].modifiers;
        assert!(matches!(
            &mods[0],
            FieldModifier::Default {
                value: DefaultValue::String(s)
            } if s == "active"
        ));
    }

    #[test]
    fn parse_default_integer() {
        let schema = parse_one("schema S { count: integer default(0) }");
        let mods = &schema.fields[0].modifiers;
        assert!(matches!(
            &mods[0],
            FieldModifier::Default {
                value: DefaultValue::Integer(0)
            }
        ));
    }

    #[test]
    fn parse_default_boolean_true() {
        let schema = parse_one("schema S { active: boolean default(true) }");
        let mods = &schema.fields[0].modifiers;
        assert!(matches!(
            &mods[0],
            FieldModifier::Default {
                value: DefaultValue::Boolean(true)
            }
        ));
    }

    #[test]
    fn parse_default_boolean_false() {
        let schema = parse_one("schema S { active: boolean default(false) }");
        let mods = &schema.fields[0].modifiers;
        assert!(matches!(
            &mods[0],
            FieldModifier::Default {
                value: DefaultValue::Boolean(false)
            }
        ));
    }

    // -- Annotations --

    #[test]
    fn parse_version_annotation() {
        let schema = parse_one("@version(2) schema S { name: text }");
        assert_eq!(schema.annotations.len(), 1);
        match &schema.annotations[0] {
            Annotation::Version { version } => assert_eq!(version.get(), 2),
            other => panic!("expected Version, got {other:?}"),
        }
    }

    #[test]
    fn parse_display_annotation() {
        let schema = parse_one(r#"@display("name") schema S { name: text }"#);
        assert_eq!(schema.annotations.len(), 1);
        match &schema.annotations[0] {
            Annotation::Display { field } => assert_eq!(field.as_str(), "name"),
            other => panic!("expected Display, got {other:?}"),
        }
    }

    #[test]
    fn parse_multiple_annotations() {
        let schema = parse_one(
            r#"@version(3)
            @display("title")
            schema S { title: text }"#,
        );
        assert_eq!(schema.annotations.len(), 2);
    }

    // -- Multiple schemas --

    #[test]
    fn parse_multiple_schemas() {
        let schemas = parse(
            "schema Contact { name: text }
             schema Company { name: text }",
        )
        .unwrap();
        assert_eq!(schemas.len(), 2);
        assert_eq!(schemas[0].name.as_str(), "Contact");
        assert_eq!(schemas[1].name.as_str(), "Company");
    }

    // -- Comments --

    #[test]
    fn parse_with_line_comments() {
        let schema = parse_one(
            "// This is a contact schema
            schema Contact {
                // The contact's name
                name: text required
            }",
        );
        assert_eq!(schema.name.as_str(), "Contact");
        assert_eq!(schema.fields.len(), 1);
    }

    #[test]
    fn parse_with_block_comments() {
        let schema = parse_one(
            "/* CRM Contact */
            schema Contact {
                name: text /* full name */ required
            }",
        );
        assert_eq!(schema.fields.len(), 1);
        assert!(schema.fields[0].is_required());
    }

    // -- Recovery --

    /// Every error in `source` as the text it points at.
    fn mistakes(source: &str) -> Vec<String> {
        parse(source)
            .unwrap_err()
            .iter()
            .map(|error| match error.span() {
                Some(span) => source[span.start..span.end].to_string(),
                None => "<end>".to_string(),
            })
            .collect()
    }

    #[test]
    fn every_broken_field_is_reported_once() {
        assert_eq!(
            mistakes(
                r#"schema Task {
                    title: txt(max: 80) required @require("title != ''", "Needed")
                    done: bool
                    due text
                    size: integer(min: 9, max: 1) @owner
                    notes: text @bogus(a: "b")
                }
                @display("name")
                schema Person { name: strng }"#
            ),
            ["txt", "bool", "text", "(", "bogus", "strng"]
        );
    }

    #[test]
    fn a_broken_schema_does_not_add_errors_to_the_next() {
        for (source, expected) in [
            (
                "schema task { a: text @owner }\nschema B { b: text }",
                "task",
            ),
            ("schma A { a: text @owner }\nschema B { b: text }", "schma"),
            ("schema A a: text @owner }\nschema B { b: text }", "a"),
            ("schema { a: text @owner }\nschema B { b: text }", "{"),
            ("@bogus schema A { a: text @owner }", "bogus"),
        ] {
            assert_eq!(mistakes(source), [expected], "{source}");
        }
    }

    #[test]
    fn a_missing_closing_brace_is_reported_where_the_next_schema_starts() {
        let next = "@export(formats: [csv], max_rows: 5)\nschema B { b: text @exportable }";
        for body in ["a: text", "a: composite { b: text", "a: txt"] {
            let source = format!("schema A {{ {body}\n{next}");
            let errors = parse(&source).unwrap_err();
            let last = errors.last().unwrap();
            assert!(
                matches!(last, DslError::UnexpectedToken { expected, .. } if expected == "'}'"),
                "{source}: {errors:?}"
            );
            assert_eq!(last.span().unwrap().start, source.find("@export(").unwrap());
        }
    }

    #[test]
    fn an_unclosed_parenthesis_does_not_hide_the_next_field() {
        assert_eq!(
            mistakes("schema A {\n a: text(max: 10 required\n b: txt\n}"),
            ["required", "txt"]
        );
    }

    #[test]
    fn mistakes_inside_a_composite_stay_there() {
        assert_eq!(
            mistakes("schema A { a: composite { b: txt c: text c: text } required d: bool }"),
            ["txt", "c", "bool"]
        );
    }

    #[test]
    fn unknown_words_after_a_type_are_modifiers() {
        let errors = parse("schema A {\n a: text optional\n b: text\n}").unwrap_err();
        assert!(
            matches!(&errors[..], [DslError::UnknownModifier { name, .. }] if name == "optional")
        );
    }

    #[test]
    fn duplicates_point_at_the_repeat() {
        let source = "@version(1) @version(2) schema A { a: text }";
        assert_eq!(parse(source).unwrap_err()[0].span().unwrap().start, 12);
        let source = "schema A { a: text b: text a: text }";
        assert_eq!(parse(source).unwrap_err()[0].span().unwrap().start, 27);
    }

    #[test]
    fn all_rule_errors_in_a_schema_are_reported() {
        let errors = parse(
            r#"schema A { a: integer @require("a + 1", "x") b: integer @require("b + 1", "x") }"#,
        )
        .unwrap_err();
        assert_eq!(errors.len(), 2, "{errors:?}");
    }

    #[test]
    fn annotation_lists_match_the_parser() {
        let unknown = |source: String| {
            parse(&source).is_err_and(|errors| {
                errors
                    .iter()
                    .any(|error| matches!(error, DslError::UnknownAnnotation { .. }))
            })
        };
        for name in SCHEMA_ANNOTATIONS {
            assert!(
                !unknown(format!("@{name} schema A {{ a: text }}")),
                "{name}"
            );
        }
        for name in FIELD_ANNOTATIONS {
            assert!(
                !unknown(format!("schema A {{ a: text @{name} }}")),
                "{name}"
            );
        }
    }

    // -- Error cases --

    #[test]
    fn error_empty_schema() {
        let result = parse("schema Empty { }");
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(matches!(&errors[0], DslError::EmptySchema { name, .. } if name == "Empty"));
    }

    #[test]
    fn error_missing_opening_brace() {
        let result = parse("schema Contact name: text }");
        assert!(result.is_err());
    }

    #[test]
    fn error_invalid_schema_name() {
        let result = parse("schema contact { name: text }");
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(matches!(
            &errors[0],
            DslError::InvalidSchemaName { name, .. } if name == "contact"
        ));
    }

    #[test]
    fn error_duplicate_field_name() {
        let result = parse("schema S { name: text name: text }");
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(matches!(
            &errors[0],
            DslError::DuplicateFieldName { name, .. } if name == "name"
        ));
    }

    #[test]
    fn error_duplicate_annotation() {
        let result = parse("@version(1) @version(2) schema S { name: text }");
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(matches!(
            &errors[0],
            DslError::DuplicateAnnotation { kind, .. } if kind == "version"
        ));
    }

    #[test]
    fn error_empty_enum() {
        let result = parse(r#"schema S { status: enum() }"#);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(matches!(&errors[0], DslError::EmptyEnumVariants { .. }));
    }

    #[test]
    fn error_duplicate_enum_variant() {
        let result = parse(r#"schema S { status: enum("a", "b", "a") }"#);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(matches!(
            &errors[0],
            DslError::DuplicateEnumVariant { variant, .. } if variant == "a"
        ));
    }

    #[test]
    fn error_invalid_integer_range() {
        let result = parse("schema S { x: integer(min: 100, max: 0) }");
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(matches!(
            &errors[0],
            DslError::InvalidIntegerRange {
                min: 100,
                max: 0,
                ..
            }
        ));
    }

    #[test]
    fn error_unexpected_eof() {
        let result = parse("schema Contact {");
        assert!(result.is_err());
    }

    // -- Utility tests --

    #[test]
    fn unquote_simple() {
        assert_eq!(unquote_string(r#""hello""#), "hello");
    }

    #[test]
    fn unquote_escapes() {
        assert_eq!(unquote_string(r#""hello \"world\"""#), r#"hello "world""#);
        assert_eq!(unquote_string(r#""line1\nline2""#), "line1\nline2");
        assert_eq!(unquote_string(r#""tab\there""#), "tab\there");
    }

    #[test]
    fn unquote_empty() {
        assert_eq!(unquote_string(r#""""#), "");
    }

    // -- New annotation parsing (Phase 1B) --

    #[test]
    fn parse_system_annotation() {
        let schema = parse_one("@system schema S { name: text }");
        assert_eq!(schema.annotations.len(), 1);
        assert!(matches!(&schema.annotations[0], Annotation::System));
    }

    #[test]
    fn parse_system_no_parens() {
        // @system should work without parentheses
        let schema = parse_one("@system schema S { name: text }");
        assert!(matches!(&schema.annotations[0], Annotation::System));
    }

    #[test]
    fn parse_access_annotation_full() {
        let schema = parse_one(
            r#"@access(read: ["sales", "admin"], write: ["admin"], delete: ["admin"], cross_tenant_read: ["super_admin"]) schema S { name: text }"#,
        );
        assert_eq!(schema.annotations.len(), 1);
        match &schema.annotations[0] {
            Annotation::Access {
                read,
                write,
                delete,
                cross_tenant_read,
            } => {
                assert_eq!(read, &["sales", "admin"]);
                assert_eq!(write, &["admin"]);
                assert_eq!(delete, &["admin"]);
                assert_eq!(cross_tenant_read, &["super_admin"]);
            }
            other => panic!("expected Access, got {other:?}"),
        }
    }

    #[test]
    fn parse_access_annotation_partial() {
        let schema =
            parse_one(r#"@access(read: ["viewer"], write: ["editor"]) schema S { name: text }"#);
        match &schema.annotations[0] {
            Annotation::Access {
                read,
                write,
                delete,
                cross_tenant_read,
            } => {
                assert_eq!(read, &["viewer"]);
                assert_eq!(write, &["editor"]);
                assert!(delete.is_empty());
                assert!(cross_tenant_read.is_empty());
            }
            other => panic!("expected Access, got {other:?}"),
        }
    }

    #[test]
    fn parse_access_annotation_empty() {
        let schema = parse_one("@access() schema S { name: text }");
        match &schema.annotations[0] {
            Annotation::Access {
                read,
                write,
                delete,
                cross_tenant_read,
            } => {
                assert!(read.is_empty());
                assert!(write.is_empty());
                assert!(delete.is_empty());
                assert!(cross_tenant_read.is_empty());
            }
            other => panic!("expected Access, got {other:?}"),
        }
    }

    #[test]
    fn parse_tenant_root() {
        let schema = parse_one("@tenant(root) schema S { name: text }");
        assert_eq!(schema.annotations.len(), 1);
        assert!(matches!(
            &schema.annotations[0],
            Annotation::Tenant(TenantKind::Root)
        ));
    }

    #[test]
    fn parse_tenant_child() {
        let schema = parse_one(r#"@tenant(parent: "Organization") schema S { name: text }"#);
        match &schema.annotations[0] {
            Annotation::Tenant(TenantKind::Child { parent }) => {
                assert_eq!(parent.as_str(), "Organization");
            }
            other => panic!("expected Tenant(Child), got {other:?}"),
        }
    }

    #[test]
    fn parse_field_owner() {
        let schema = parse_one("schema S { user_id: text @owner }");
        assert_eq!(schema.fields[0].annotations.len(), 1);
        assert!(matches!(
            &schema.fields[0].annotations[0],
            FieldAnnotation::Owner
        ));
        assert!(schema.fields[0].has_owner());
    }

    #[test]
    fn parse_field_access() {
        let schema =
            parse_one(r#"schema S { salary: float @field_access(read: ["hr"], write: ["hr"]) }"#);
        match &schema.fields[0].annotations[0] {
            FieldAnnotation::FieldAccess { read, write } => {
                assert_eq!(read, &["hr"]);
                assert_eq!(write, &["hr"]);
            }
            other => panic!("expected FieldAccess, got {other:?}"),
        }
    }

    #[test]
    fn parse_combined_schema_annotations() {
        let schema = parse_one(r#"@system @access(read: ["admin"]) schema S { name: text }"#);
        assert_eq!(schema.annotations.len(), 2);
        assert!(matches!(&schema.annotations[0], Annotation::System));
        assert!(matches!(&schema.annotations[1], Annotation::Access { .. }));
    }

    #[test]
    fn parse_field_with_modifiers_and_annotations() {
        let schema = parse_one("schema S { name: text required @owner }");
        assert!(schema.fields[0].is_required());
        assert!(schema.fields[0].has_owner());
    }

    #[test]
    fn error_unknown_annotation() {
        let result = parse("@bogus schema S { name: text }");
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(matches!(
            &errors[0],
            DslError::UnknownAnnotation { name, .. } if name == "bogus"
        ));
    }

    #[test]
    fn error_unknown_field_annotation() {
        let result = parse("schema S { x: text @bogus }");
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(matches!(
            &errors[0],
            DslError::UnknownAnnotation { name, .. } if name == "bogus"
        ));
    }

    #[test]
    fn error_invalid_tenant_arg() {
        let result = parse("@tenant(invalid) schema S { name: text }");
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(matches!(&errors[0], DslError::UnexpectedToken { .. }));
    }

    #[test]
    fn parse_multiple_field_annotations() {
        let schema = parse_one(
            r#"schema S { salary: float @owner @field_access(read: ["hr"], write: ["hr"]) }"#,
        );
        assert_eq!(schema.fields[0].annotations.len(), 2);
        assert!(matches!(
            &schema.fields[0].annotations[0],
            FieldAnnotation::Owner
        ));
        assert!(matches!(
            &schema.fields[0].annotations[1],
            FieldAnnotation::FieldAccess { .. }
        ));
    }

    // -- @widget annotation --

    #[test]
    fn parse_widget_annotation() {
        let schema = parse_one(r#"schema S { status: text @widget("status_badge") }"#);
        assert_eq!(schema.fields[0].annotations.len(), 1);
        match &schema.fields[0].annotations[0] {
            FieldAnnotation::Widget { widget_type } => {
                assert_eq!(*widget_type, WidgetType::StatusBadge);
            }
            other => panic!("expected Widget, got {other:?}"),
        }
    }

    #[test]
    fn parse_widget_annotation_progress() {
        let schema = parse_one(r#"schema S { completion: float @widget("progress") }"#);
        match &schema.fields[0].annotations[0] {
            FieldAnnotation::Widget { widget_type } => {
                assert_eq!(*widget_type, WidgetType::Progress);
            }
            other => panic!("expected Widget, got {other:?}"),
        }
    }

    #[test]
    fn parse_widget_annotation_all_canonical_variants() {
        // Every variant of WidgetType must parse successfully.
        for variant in WidgetType::VARIANTS {
            let source = format!(r#"schema S {{ f: text @widget("{}") }}"#, variant.as_str());
            let schema = parse_one(&source);
            match &schema.fields[0].annotations[0] {
                FieldAnnotation::Widget { widget_type } => {
                    assert_eq!(
                        *widget_type,
                        *variant,
                        "variant {} did not round-trip",
                        variant.as_str()
                    );
                }
                other => panic!("expected Widget for {}, got {other:?}", variant.as_str()),
            }
        }
    }

    #[test]
    fn parse_kanban_column_annotation() {
        let schema = parse_one("schema S { stage: text @kanban_column }");
        assert_eq!(schema.fields[0].annotations.len(), 1);
        assert!(matches!(
            &schema.fields[0].annotations[0],
            FieldAnnotation::KanbanColumn
        ));
    }

    #[test]
    fn parse_field_with_widget_and_modifiers() {
        let schema = parse_one(r#"schema S { status: text required @widget("status_badge") }"#);
        assert!(schema.fields[0].is_required());
        match &schema.fields[0].annotations[0] {
            FieldAnnotation::Widget { widget_type } => {
                assert_eq!(*widget_type, WidgetType::StatusBadge);
            }
            other => panic!("expected Widget, got {other:?}"),
        }
    }

    #[test]
    fn parse_field_with_kanban_and_widget() {
        let schema =
            parse_one(r#"schema S { stage: text @kanban_column @widget("status_badge") }"#);
        assert_eq!(schema.fields[0].annotations.len(), 2);
        assert!(matches!(
            &schema.fields[0].annotations[0],
            FieldAnnotation::KanbanColumn
        ));
        assert!(matches!(
            &schema.fields[0].annotations[1],
            FieldAnnotation::Widget { .. }
        ));
    }

    // -- @format annotation --

    #[test]
    fn parse_format_currency() {
        let schema = parse_one(r#"schema S { price: float @format("currency") }"#);
        assert_eq!(schema.fields[0].annotations.len(), 1);
        match &schema.fields[0].annotations[0] {
            FieldAnnotation::Format { format_type } => {
                assert_eq!(*format_type, FormatType::Currency);
            }
            other => panic!("expected Format, got {other:?}"),
        }
    }

    #[test]
    fn parse_format_percent() {
        let schema = parse_one(r#"schema S { rate: float @format("percent") }"#);
        match &schema.fields[0].annotations[0] {
            FieldAnnotation::Format { format_type } => {
                assert_eq!(*format_type, FormatType::Percent);
            }
            other => panic!("expected Format, got {other:?}"),
        }
    }

    #[test]
    fn parse_format_annotation_all_canonical_variants() {
        // Every variant of FormatType must parse successfully.
        for variant in FormatType::VARIANTS {
            let source = format!(r#"schema S {{ f: float @format("{}") }}"#, variant.as_str());
            let schema = parse_one(&source);
            match &schema.fields[0].annotations[0] {
                FieldAnnotation::Format { format_type } => {
                    assert_eq!(
                        *format_type,
                        *variant,
                        "variant {} did not round-trip",
                        variant.as_str()
                    );
                }
                other => panic!("expected Format for {}, got {other:?}", variant.as_str()),
            }
        }
    }

    #[test]
    fn error_format_colon_suffix_rejected() {
        // Colon-suffix currency symbol support (e.g. `currency:$`) was
        // removed in favor of a closed FormatType vocabulary.
        let result = parse(r#"schema S { price: float @format("currency:$") }"#);
        let errors = result.expect_err("colon suffix must be rejected");
        match &errors[0] {
            DslError::UnknownFormatType { value, valid, .. } => {
                assert_eq!(value, "currency:$");
                assert!(valid.contains(&"currency"));
            }
            other => panic!("expected UnknownFormatType, got {other:?}"),
        }
    }

    #[test]
    fn error_format_euro_colon_suffix_rejected() {
        let result = parse(r#"schema S { price: float @format("currency:€") }"#);
        let errors = result.expect_err("colon suffix must be rejected");
        assert!(matches!(
            &errors[0],
            DslError::UnknownFormatType { value, .. } if value == "currency:€"
        ));
    }

    #[test]
    fn error_unknown_format_type() {
        let result = parse(r#"schema S { x: float @format("bogus") }"#);
        let errors = result.expect_err("bogus format type must be rejected");
        match &errors[0] {
            DslError::UnknownFormatType { value, valid, .. } => {
                assert_eq!(value, "bogus");
                assert_eq!(valid.len(), 7);
                let msg = errors[0].to_string();
                assert!(msg.contains("unknown format type"));
                assert!(msg.contains("bogus"));
                assert!(msg.contains("valid format types"));
                assert!(msg.contains("currency"));
            }
            other => panic!("expected UnknownFormatType, got {other:?}"),
        }
    }

    #[test]
    fn parse_format_with_modifiers() {
        let schema = parse_one(r#"schema S { price: float required @format("currency") }"#);
        assert!(schema.fields[0].is_required());
        assert_eq!(schema.fields[0].format_hint(), Some("currency"));
        assert_eq!(
            schema.fields[0].format_type_hint(),
            Some(FormatType::Currency)
        );
    }

    #[test]
    fn error_unknown_widget_type() {
        let result = parse(r#"schema S { x: text @widget("nonexistent") }"#);
        let errors = result.expect_err("unknown widget type must be rejected");
        match &errors[0] {
            DslError::UnknownWidgetType { value, valid, span } => {
                assert_eq!(value, "nonexistent");
                assert_eq!(valid.len(), 17);
                // Span should point at the quoted literal, not the whole line.
                assert!(span.end > span.start);
                let msg = errors[0].to_string();
                assert!(msg.contains("unknown widget type"));
                assert!(msg.contains("nonexistent"));
                assert!(msg.contains("valid widget types"));
                assert!(msg.contains("status_badge"));
            }
            other => panic!("expected UnknownWidgetType, got {other:?}"),
        }
    }

    #[test]
    fn error_legacy_widget_tokens_rejected() {
        // Tokens the old ad-hoc allow list accepted must now be rejected:
        // `relative_time`, `link`, and `currency` are no longer widget types
        // (`currency` moved to FormatType, `relative_time` -> `@format("relative")`,
        // `link` -> `url`).
        for legacy in ["relative_time", "link", "currency"] {
            let source = format!(r#"schema S {{ f: text @widget("{legacy}") }}"#);
            let result = parse(&source);
            assert!(
                result.is_err(),
                "legacy widget token '{legacy}' must be rejected"
            );
        }
    }

    // -- @enum_colors annotation --

    #[test]
    fn parse_enum_colors_basic() {
        let schema = parse_one(
            r#"schema S { stage: enum("new", "won", "lost") @enum_colors(won: "green", lost: "red") }"#,
        );
        assert_eq!(schema.fields[0].annotations.len(), 1);
        match &schema.fields[0].annotations[0] {
            FieldAnnotation::EnumColors { colors } => {
                assert_eq!(colors.len(), 2);
                assert_eq!(colors.get("won"), Some(&EnumColor::Green));
                assert_eq!(colors.get("lost"), Some(&EnumColor::Red));
            }
            other => panic!("expected EnumColors, got {other:?}"),
        }
    }

    #[test]
    fn parse_enum_colors_all_color_variants() {
        for color in EnumColor::VARIANTS {
            let source = format!(
                r#"schema S {{ s: enum("only") @enum_colors(only: "{}") }}"#,
                color.as_str()
            );
            let schema = parse_one(&source);
            match &schema.fields[0].annotations[0] {
                FieldAnnotation::EnumColors { colors } => {
                    assert_eq!(colors.get("only"), Some(color));
                }
                other => panic!("expected EnumColors for {}, got {other:?}", color.as_str()),
            }
        }
    }

    #[test]
    fn error_enum_colors_on_non_enum() {
        let result = parse(r#"schema S { name: text @enum_colors(a: "red") }"#);
        let errors = result.expect_err("enum_colors on non-enum must be rejected");
        assert!(matches!(errors[0], DslError::EnumColorsOnNonEnum { .. }));
    }

    #[test]
    fn error_enum_colors_unknown_variant() {
        let result = parse(r#"schema S { s: enum("a", "b") @enum_colors(c: "red") }"#);
        let errors = result.expect_err("unknown variant must be rejected");
        match &errors[0] {
            DslError::UnknownEnumColorsVariant { variant, valid, .. } => {
                assert_eq!(variant, "c");
                assert_eq!(valid, &vec!["a".to_string(), "b".to_string()]);
            }
            other => panic!("expected UnknownEnumColorsVariant, got {other:?}"),
        }
    }

    #[test]
    fn error_enum_colors_unknown_color() {
        let result = parse(r#"schema S { s: enum("a") @enum_colors(a: "chartreuse") }"#);
        let errors = result.expect_err("unknown color must be rejected");
        assert!(
            matches!(&errors[0], DslError::UnknownEnumColor { value, .. } if value == "chartreuse")
        );
    }

    #[test]
    fn error_enum_colors_duplicate_variant() {
        let result = parse(r#"schema S { s: enum("a", "b") @enum_colors(a: "red", a: "green") }"#);
        let errors = result.expect_err("duplicate variant must be rejected");
        assert!(matches!(
            &errors[0],
            DslError::DuplicateEnumColorsVariant { variant, .. } if variant == "a"
        ));
    }

    #[test]
    fn parse_enum_colors_accessor_on_field_definition() {
        let schema =
            parse_one(r#"schema S { stage: enum("a", "b") @enum_colors(a: "green", b: "red") }"#);
        let colors = schema.fields[0]
            .enum_colors()
            .expect("enum_colors() must return Some");
        assert_eq!(colors.get("a"), Some(&EnumColor::Green));
        assert_eq!(colors.get("b"), Some(&EnumColor::Red));
    }

    // -- @list annotation --

    #[test]
    fn parse_list_primary() {
        let schema = parse_one(r#"schema S { title: text @list(primary) }"#);
        assert_eq!(schema.fields[0].list_hint(), Some(ListHint::Primary));
    }

    #[test]
    fn parse_list_column() {
        let schema = parse_one(r#"schema S { amount: integer @list(column) }"#);
        assert_eq!(schema.fields[0].list_hint(), Some(ListHint::Column));
    }

    #[test]
    fn parse_list_hidden() {
        let schema = parse_one(r#"schema S { secret: text @list(hidden) }"#);
        assert_eq!(schema.fields[0].list_hint(), Some(ListHint::Hidden));
    }

    #[test]
    fn parse_list_all_variants_round_trip() {
        for v in ListHint::VARIANTS {
            let source = format!(r#"schema S {{ f: text @list({}) }}"#, v.as_str());
            let schema = parse_one(&source);
            assert_eq!(schema.fields[0].list_hint(), Some(*v));
        }
    }

    #[test]
    fn error_list_unknown_hint() {
        let result = parse(r#"schema S { f: text @list(bogus) }"#);
        let errors = result.expect_err("unknown list hint must be rejected");
        match &errors[0] {
            DslError::UnknownListHint { value, valid, .. } => {
                assert_eq!(value, "bogus");
                assert!(valid.contains(&"primary"));
            }
            other => panic!("expected UnknownListHint, got {other:?}"),
        }
    }

    #[test]
    fn error_list_multiple_primary() {
        let result = parse(r#"schema S { a: text @list(primary) b: text @list(primary) }"#);
        let errors = result.expect_err("multiple @list(primary) must be rejected");
        match &errors[0] {
            DslError::MultiplePrimaryListHints {
                first_field,
                second_field,
                ..
            } => {
                assert_eq!(first_field, "a");
                assert_eq!(second_field, "b");
            }
            other => panic!("expected MultiplePrimaryListHints, got {other:?}"),
        }
    }

    #[test]
    fn list_primary_does_not_conflict_across_schemas() {
        // Two schemas each with their own @list(primary) must both parse.
        let schemas = parse(
            r#"schema A { title: text @list(primary) }
schema B { title: text @list(primary) }"#,
        )
        .unwrap();
        assert_eq!(schemas.len(), 2);
    }

    // -- @dashboard annotation --

    #[test]
    fn parse_dashboard_full() {
        let schema = parse_one(
            r#"@dashboard(widgets: ["count", "sum:value"], layout: "kanban", group_by: "stage", sort_default: "-expected_close") schema S { name: text }"#,
        );
        match &schema.annotations[0] {
            Annotation::Dashboard {
                widgets,
                layout,
                group_by,
                sort_default,
            } => {
                assert_eq!(widgets, &["count", "sum:value"]);
                assert_eq!(layout.as_deref(), Some("kanban"));
                assert_eq!(group_by.as_deref(), Some("stage"));
                assert_eq!(sort_default.as_deref(), Some("-expected_close"));
            }
            other => panic!("expected Dashboard, got {other:?}"),
        }
    }

    #[test]
    fn parse_dashboard_widgets_only() {
        let schema = parse_one(r#"@dashboard(widgets: ["count"]) schema S { name: text }"#);
        match &schema.annotations[0] {
            Annotation::Dashboard {
                widgets,
                layout,
                group_by,
                sort_default,
            } => {
                assert_eq!(widgets, &["count"]);
                assert!(layout.is_none());
                assert!(group_by.is_none());
                assert!(sort_default.is_none());
            }
            other => panic!("expected Dashboard, got {other:?}"),
        }
    }

    #[test]
    fn parse_dashboard_empty() {
        let schema = parse_one("@dashboard() schema S { name: text }");
        match &schema.annotations[0] {
            Annotation::Dashboard {
                widgets,
                layout,
                group_by,
                sort_default,
            } => {
                assert!(widgets.is_empty());
                assert!(layout.is_none());
                assert!(group_by.is_none());
                assert!(sort_default.is_none());
            }
            other => panic!("expected Dashboard, got {other:?}"),
        }
    }

    #[test]
    fn parse_webhook_bare() {
        let schema = parse_one("@webhook schema S { name: text }");
        match &schema.annotations[0] {
            Annotation::Webhook {
                events,
                url,
                secret,
            } => {
                assert!(events.is_empty());
                assert!(url.is_none());
                assert!(secret.is_none());
            }
            other => panic!("expected Webhook, got {other:?}"),
        }
    }

    #[test]
    fn parse_webhook_events_only() {
        let schema =
            parse_one(r#"@webhook(events: ["created", "updated"]) schema S { name: text }"#);
        match &schema.annotations[0] {
            Annotation::Webhook {
                events,
                url,
                secret,
            } => {
                assert_eq!(events, &["created", "updated"]);
                assert!(url.is_none());
                assert!(secret.is_none());
            }
            other => panic!("expected Webhook, got {other:?}"),
        }
    }

    #[test]
    fn parse_webhook_full() {
        let schema = parse_one(
            r#"@webhook(events: ["created"], url: "https://example.com/hook", secret: "my-secret") schema S { name: text }"#,
        );
        match &schema.annotations[0] {
            Annotation::Webhook {
                events,
                url,
                secret,
            } => {
                assert_eq!(events, &["created"]);
                assert_eq!(url.as_deref(), Some("https://example.com/hook"));
                assert_eq!(secret.as_deref(), Some("my-secret"));
            }
            other => panic!("expected Webhook, got {other:?}"),
        }
    }

    #[test]
    fn parse_webhook_url_no_events() {
        let schema =
            parse_one(r#"@webhook(url: "https://example.com/hook") schema S { name: text }"#);
        match &schema.annotations[0] {
            Annotation::Webhook {
                events,
                url,
                secret,
            } => {
                assert!(events.is_empty());
                assert_eq!(url.as_deref(), Some("https://example.com/hook"));
                assert!(secret.is_none());
            }
            other => panic!("expected Webhook, got {other:?}"),
        }
    }

    #[test]
    fn parse_webhook_invalid_event() {
        let result = parse(r#"@webhook(events: ["created", "exploded"]) schema S { name: text }"#);
        assert!(result.is_err());
    }

    // -- Size literal parsing --

    #[test]
    fn size_literal_plain_integer() {
        assert_eq!(parse_size_literal("0"), Some(0));
        assert_eq!(parse_size_literal("1024"), Some(1024));
        assert_eq!(parse_size_literal("25000000"), Some(25_000_000));
    }

    #[test]
    fn size_literal_with_b_suffix() {
        assert_eq!(parse_size_literal("512B"), Some(512));
        assert_eq!(parse_size_literal("512b"), Some(512));
    }

    #[test]
    fn size_literal_kb_mb_gb_tb() {
        assert_eq!(parse_size_literal("1KB"), Some(1024));
        assert_eq!(parse_size_literal("25MB"), Some(25 * 1024 * 1024));
        assert_eq!(parse_size_literal("1GB"), Some(1024u64.pow(3)));
        assert_eq!(parse_size_literal("2TB"), Some(2 * 1024u64.pow(4)));
    }

    #[test]
    fn size_literal_iec_suffix_forms() {
        assert_eq!(parse_size_literal("1KiB"), Some(1024));
        assert_eq!(parse_size_literal("25MiB"), Some(25 * 1024 * 1024));
        assert_eq!(parse_size_literal("1GiB"), Some(1024u64.pow(3)));
    }

    #[test]
    fn size_literal_short_suffix() {
        assert_eq!(parse_size_literal("1K"), Some(1024));
        assert_eq!(parse_size_literal("4M"), Some(4 * 1024 * 1024));
        assert_eq!(parse_size_literal("1G"), Some(1024u64.pow(3)));
    }

    #[test]
    fn size_literal_case_insensitive_suffix() {
        assert_eq!(parse_size_literal("25mb"), Some(25 * 1024 * 1024));
        assert_eq!(parse_size_literal("25Mb"), Some(25 * 1024 * 1024));
        assert_eq!(parse_size_literal("25mB"), Some(25 * 1024 * 1024));
    }

    #[test]
    fn size_literal_rejects_invalid() {
        assert!(parse_size_literal("").is_none());
        assert!(parse_size_literal("   ").is_none());
        assert!(parse_size_literal("abc").is_none());
        assert!(parse_size_literal("MB").is_none());
        assert!(parse_size_literal("25XB").is_none());
        assert!(parse_size_literal("-25MB").is_none());
        assert!(parse_size_literal("25 MB x").is_none());
    }

    #[test]
    fn size_literal_overflow_returns_none() {
        // u64::MAX / 1024^4 + 1 -> checked_mul returns None for any suffix
        assert!(parse_size_literal("99999999999999999999TB").is_none());
    }

    // -- File field parsing --

    fn parse_one_file_field(source: &str) -> FileConstraints {
        let schema = parse_one(source);
        match &schema.fields[0].field_type {
            FieldType::File(c) => c.clone(),
            other => panic!("expected File, got {other:?}"),
        }
    }

    #[test]
    fn parse_file_minimal_required_params() {
        let c = parse_one_file_field(
            r#"schema S { doc: file(bucket: "documents", max_size: 1024, mime: ["application/pdf"]) }"#,
        );
        assert_eq!(c.bucket, "documents");
        assert_eq!(c.max_size_bytes, 1024);
        assert_eq!(
            c.mime_allowlist,
            vec![MimePattern::Exact("application/pdf".into())]
        );
        assert_eq!(c.access, FileAccess::Presigned);
    }

    #[test]
    fn parse_file_with_size_suffix() {
        let c = parse_one_file_field(
            r#"schema S { doc: file(bucket: "documents", max_size: "25MB", mime: ["application/pdf"]) }"#,
        );
        assert_eq!(c.max_size_bytes, 25 * 1024 * 1024);
    }

    #[test]
    fn parse_file_with_mime_wildcard() {
        let c = parse_one_file_field(
            r#"schema S { doc: file(bucket: "media", max_size: "100MB", mime: ["image/*", "video/mp4"]) }"#,
        );
        assert_eq!(
            c.mime_allowlist,
            vec![
                MimePattern::Family("image".into()),
                MimePattern::Exact("video/mp4".into()),
            ]
        );
    }

    #[test]
    fn parse_file_with_proxied_access() {
        let c = parse_one_file_field(
            r#"schema S { doc: file(bucket: "secure", max_size: "5MB", mime: ["application/pdf"], access: "proxied") }"#,
        );
        assert_eq!(c.access, FileAccess::Proxied);
    }

    #[test]
    fn parse_file_with_presigned_access_explicit() {
        let c = parse_one_file_field(
            r#"schema S { doc: file(bucket: "docs", max_size: "5MB", mime: ["application/pdf"], access: "presigned") }"#,
        );
        assert_eq!(c.access, FileAccess::Presigned);
    }

    #[test]
    fn parse_file_requires_bucket() {
        let result = parse(r#"schema S { doc: file(max_size: "5MB", mime: ["application/pdf"]) }"#);
        let err = result.unwrap_err();
        let msg = err[0].to_string();
        assert!(msg.contains("bucket"), "expected bucket error, got: {msg}");
    }

    #[test]
    fn parse_file_requires_max_size() {
        let result = parse(r#"schema S { doc: file(bucket: "docs", mime: ["application/pdf"]) }"#);
        let err = result.unwrap_err();
        let msg = err[0].to_string();
        assert!(
            msg.contains("max_size"),
            "expected max_size error, got: {msg}"
        );
    }

    #[test]
    fn parse_file_requires_mime() {
        let result = parse(r#"schema S { doc: file(bucket: "docs", max_size: "5MB") }"#);
        let err = result.unwrap_err();
        let msg = err[0].to_string();
        assert!(msg.contains("mime"), "expected mime error, got: {msg}");
    }

    #[test]
    fn parse_file_rejects_empty_bucket() {
        let result = parse(
            r#"schema S { doc: file(bucket: "", max_size: "5MB", mime: ["application/pdf"]) }"#,
        );
        assert!(result.is_err());
    }

    #[test]
    fn parse_file_rejects_zero_max_size() {
        let result = parse(
            r#"schema S { doc: file(bucket: "docs", max_size: 0, mime: ["application/pdf"]) }"#,
        );
        let err = result.unwrap_err();
        let msg = err[0].to_string();
        assert!(
            msg.contains("greater than zero"),
            "expected zero-size error, got: {msg}"
        );
    }

    #[test]
    fn parse_file_rejects_empty_mime_list() {
        let result = parse(r#"schema S { doc: file(bucket: "docs", max_size: "5MB", mime: []) }"#);
        let err = result.unwrap_err();
        let msg = err[0].to_string();
        assert!(
            msg.contains("mime list must not be empty"),
            "expected empty-mime error, got: {msg}"
        );
    }

    #[test]
    fn parse_file_rejects_bad_mime_pattern() {
        let result =
            parse(r#"schema S { doc: file(bucket: "docs", max_size: "5MB", mime: ["notamime"]) }"#);
        assert!(result.is_err());
    }

    #[test]
    fn parse_file_rejects_bad_access_value() {
        let result = parse(
            r#"schema S { doc: file(bucket: "docs", max_size: "5MB", mime: ["application/pdf"], access: "raw") }"#,
        );
        let err = result.unwrap_err();
        let msg = err[0].to_string();
        assert!(
            msg.contains("presigned") && msg.contains("proxied"),
            "expected access-value error, got: {msg}"
        );
    }

    #[test]
    fn parse_file_rejects_unknown_param() {
        let result = parse(
            r#"schema S { doc: file(bucket: "docs", max_size: "5MB", mime: ["application/pdf"], bogus: "x") }"#,
        );
        let err = result.unwrap_err();
        let msg = err[0].to_string();
        assert!(
            msg.contains("unknown file parameter"),
            "expected unknown-param error, got: {msg}"
        );
    }

    #[test]
    fn parse_file_rejects_bad_size_literal() {
        let result = parse(
            r#"schema S { doc: file(bucket: "docs", max_size: "25XB", mime: ["application/pdf"]) }"#,
        );
        let err = result.unwrap_err();
        let msg = err[0].to_string();
        assert!(
            msg.contains("invalid size literal"),
            "expected size-literal error, got: {msg}"
        );
    }

    #[test]
    fn parse_file_with_required_modifier() {
        let schema = parse_one(
            r#"schema S { doc: file(bucket: "docs", max_size: "5MB", mime: ["application/pdf"]) required }"#,
        );
        assert!(schema.fields[0]
            .modifiers
            .iter()
            .any(|m| matches!(m, FieldModifier::Required)));
    }

    // -- CEL rule annotations: @require / @compute / @default --

    fn first_field_annotations(source: &str) -> Vec<FieldAnnotation> {
        parse_one(source).fields[0].annotations.clone()
    }

    #[test]
    fn parse_require_two_args() {
        let anns = first_field_annotations(
            r#"schema S { age: integer @require("age >= 18", "must be 18 or older") }"#,
        );
        assert_eq!(
            anns,
            vec![FieldAnnotation::Require {
                expr: "age >= 18".to_string(),
                message: "must be 18 or older".to_string(),
            }]
        );
    }

    #[test]
    fn parse_compute_one_arg_with_single_quoted_cel_literal() {
        let anns = first_field_annotations(
            r#"schema S { full_name: text @compute("first + ' ' + last") }"#,
        );
        assert_eq!(
            anns,
            vec![FieldAnnotation::Compute {
                expr: "first + ' ' + last".to_string(),
            }]
        );
    }

    #[test]
    fn parse_default_expr_annotation() {
        let anns =
            first_field_annotations(r#"schema S { created_at: datetime @default("now()") }"#);
        assert_eq!(
            anns,
            vec![FieldAnnotation::Default {
                expr: "now()".to_string(),
            }]
        );
    }

    #[test]
    fn parse_require_missing_message_is_error() {
        // `@require` requires a second positional message argument.
        let err = parse(r#"schema S { age: integer @require("age >= 18") }"#).unwrap_err();
        let msg = format!("{err:?}");
        assert!(
            msg.contains("UnexpectedToken") || msg.contains("UnexpectedEndOfInput"),
            "expected arity error, got: {msg}"
        );
    }

    #[test]
    fn parse_require_non_string_message_is_error() {
        let err = parse(r#"schema S { age: integer @require("age >= 18", 42) }"#).unwrap_err();
        let msg = format!("{err:?}");
        assert!(msg.contains("UnexpectedToken"), "got: {msg}");
    }

    #[test]
    fn parse_compute_extra_arg_is_error() {
        // `@compute` takes exactly one argument; a trailing comma/arg must fail.
        let err = parse(r#"schema S { x: text @compute("a", "b") }"#).unwrap_err();
        let msg = format!("{err:?}");
        assert!(msg.contains("UnexpectedToken"), "got: {msg}");
    }

    #[test]
    fn literal_default_and_default_annotation_coexist() {
        // The bare-keyword literal `default(5)` modifier and the `@default("...")`
        // expression annotation must parse independently on different fields.
        let schema = parse_one(
            "schema S {\n  count: integer default(5)\n  created_at: datetime @default(\"now()\")\n}",
        );
        // count: literal default modifier, no annotations.
        assert!(schema.fields[0].modifiers.iter().any(|m| matches!(
            m,
            FieldModifier::Default {
                value: DefaultValue::Integer(5)
            }
        )));
        assert!(schema.fields[0].annotations.is_empty());
        // created_at: expression default annotation, no default modifier.
        assert_eq!(
            schema.fields[1].annotations,
            vec![FieldAnnotation::Default {
                expr: "now()".to_string()
            }]
        );
        assert!(schema.fields[1].modifiers.is_empty());
    }

    #[test]
    fn malformed_cel_diagnostic_points_into_expression() {
        // `age >>> 18` is invalid CEL; the CEL parser flags the spurious third
        // `>`. The diagnostic must carry an absolute line:column that lands on
        // that character inside the expression.
        let source = "schema S {\n    age: integer @require(\"age >>> 18\", \"bad\")\n}";
        let err = parse(source).unwrap_err();
        assert_eq!(err.len(), 1);
        match &err[0] {
            DslError::InvalidCelExpression {
                line,
                column,
                message,
                ..
            } => {
                assert_eq!(*line, 2, "error should be on the field's line");
                // Independently locate the offending `>>>` run; the CEL parser
                // reports the position of the third `>` (offset 5 within
                // `age >>> 18`). Compute the expected 1-based column.
                let line2 = source.lines().nth(1).unwrap();
                let cel_content_col = line2.find("age >>>").unwrap();
                // offset 5 into "age >>> 18" -> the 6th char (3rd '>').
                let expected_col = cel_content_col + 5 + 1;
                assert_eq!(*column, expected_col, "column should point at the bad `>`");
                // Sanity-check the character under the reported column really is
                // the third `>`.
                let byte_at = line2.chars().nth(column - 1).unwrap();
                assert_eq!(byte_at, '>');
                assert!(!message.is_empty());
            }
            other => panic!("expected InvalidCelExpression, got {other:?}"),
        }
    }

    #[test]
    fn malformed_cel_diagnostic_display_format() {
        let source = "schema S {\n    x: text @compute(\"1 +\")\n}";
        let err = parse(source).unwrap_err();
        let rendered = err[0].to_string();
        // Format: `<line>:<col>: invalid expression: <cel message>`.
        assert!(
            rendered.starts_with("2:"),
            "diagnostic should start with line 2, got: {rendered}"
        );
        assert!(rendered.contains("invalid expression:"), "got: {rendered}");
    }

    #[test]
    fn require_with_escaped_message_roundtrips_quote() {
        // A message containing a double-quote must be escaped in source and
        // unescaped back to the raw text on parse.
        let anns = first_field_annotations(
            r#"schema S { age: integer @require("age >= 18", "say \"yes\"") }"#,
        );
        assert_eq!(
            anns,
            vec![FieldAnnotation::Require {
                expr: "age >= 18".to_string(),
                message: "say \"yes\"".to_string(),
            }]
        );
    }

    // -- #104: apply-time type-checking of rule expressions --

    #[test]
    fn typecheck_accepts_boolean_require() {
        // `age >= 18` is boolean -> valid `@require`.
        let schema = parse_one(r#"schema S { age: integer @require("age >= 18", "must be 18") }"#);
        assert_eq!(schema.fields.len(), 1);
    }

    #[test]
    fn typecheck_accepts_now_variable_default_on_datetime() {
        // `now` is the injected Timestamp variable -> assignable to a datetime.
        let schema = parse_one(r#"schema S { created_at: datetime @default("now") }"#);
        assert_eq!(schema.fields.len(), 1);
    }

    #[test]
    fn typecheck_accepts_dyn_string_concat_compute() {
        // `first + ' ' + last` over unknown idents infers Dyn -> must not regress.
        let schema = parse_one(r#"schema S { full_name: text @compute("first + ' ' + last") }"#);
        assert_eq!(schema.fields.len(), 1);
    }

    #[test]
    fn typecheck_accepts_now_call_default_on_datetime() {
        // `now()` is a call (Dyn), distinct from the `now` variable -> must not
        // be rejected (back-compat with existing fixtures).
        let schema = parse_one(r#"schema S { created_at: datetime @default("now()") }"#);
        assert_eq!(schema.fields.len(), 1);
    }

    #[test]
    fn typecheck_rejects_non_boolean_require() {
        // `age` (an integer) is not boolean -> `@require` type error.
        let source = r#"schema S { age: integer @require("age", "x") }"#;
        let errs = parse(source).unwrap_err();
        assert_eq!(errs.len(), 1);
        match &errs[0] {
            DslError::RuleTypeError {
                message,
                line,
                column,
                ..
            } => {
                assert!(message.contains("boolean"), "got: {message}");
                assert_eq!(*line, 1);
                assert!(*column >= 1);
            }
            other => panic!("expected RuleTypeError, got {other:?}"),
        }
    }

    #[test]
    fn typecheck_rejects_int_compute_into_text() {
        // sibling `count` is integer -> `count + 1` infers Int, not assignable to
        // a text field.
        let source = r#"schema S { label: text @compute("count + 1") count: integer }"#;
        let errs = parse(source).unwrap_err();
        assert_eq!(errs.len(), 1);
        match &errs[0] {
            DslError::RuleTypeError {
                message,
                line,
                column,
                ..
            } => {
                assert!(message.contains("not assignable"), "got: {message}");
                assert!(message.contains("Text"), "got: {message}");
                assert_eq!(*line, 1);
                assert!(*column >= 1);
            }
            other => panic!("expected RuleTypeError, got {other:?}"),
        }
    }

    #[test]
    fn typecheck_rejects_double_default_into_integer() {
        // `1.0` is a double -> not assignable to an integer field.
        let source = r#"schema S { n: integer @default("1.0") }"#;
        let errs = parse(source).unwrap_err();
        assert_eq!(errs.len(), 1);
        match &errs[0] {
            DslError::RuleTypeError {
                message,
                line,
                column,
                ..
            } => {
                assert!(message.contains("not assignable"), "got: {message}");
                assert!(message.contains("Integer"), "got: {message}");
                assert_eq!(*line, 1);
                assert!(*column >= 1);
            }
            other => panic!("expected RuleTypeError, got {other:?}"),
        }
    }

    #[test]
    fn typecheck_rule_type_error_display_format() {
        let source = "schema S {\n    age: integer @require(\"age\", \"x\")\n}";
        let errs = parse(source).unwrap_err();
        let rendered = errs[0].to_string();
        // Format: `<line>:<col>: rule type error: <message>`.
        assert!(
            rendered.starts_with("2:"),
            "diagnostic should start with line 2, got: {rendered}"
        );
        assert!(rendered.contains("rule type error:"), "got: {rendered}");
    }

    // -- @require cross-entity reads via `related.<F>.<col>` (#95) --

    #[test]
    fn cross_entity_read_in_require_over_ref_one_is_accepted() {
        // `approval` is a single-relation (Relation{One}) field, so
        // `related.approval.state` in @require is valid.
        let source = r#"schema Document {
            approval: -> Approval
            status: enum("draft", "closed") @require("status != 'closed' || related.approval.state == 'granted'", "closed documents need a granted approval")
        }"#;
        let schema = parse_one(source);
        assert_eq!(schema.fields.len(), 2);
    }

    #[test]
    fn cross_entity_read_in_compute_is_rejected() {
        let source = r#"schema Document {
            approval: -> Approval
            note: text @compute("related.approval.state")
        }"#;
        let errs = parse(source).unwrap_err();
        assert_eq!(errs.len(), 1);
        match &errs[0] {
            DslError::CrossEntityReadNotAllowedInRole { role, relation, .. } => {
                assert_eq!(*role, "@compute");
                assert_eq!(relation, "approval");
            }
            other => panic!("expected CrossEntityReadNotAllowedInRole, got {other:?}"),
        }
    }

    #[test]
    fn cross_entity_read_in_default_is_rejected() {
        let source = r#"schema Document {
            approval: -> Approval
            note: text @default("related.approval.state")
        }"#;
        let errs = parse(source).unwrap_err();
        assert_eq!(errs.len(), 1);
        assert!(matches!(
            &errs[0],
            DslError::CrossEntityReadNotAllowedInRole { role, .. } if *role == "@default"
        ));
    }

    #[test]
    fn cross_entity_read_over_to_many_relation_is_rejected() {
        // `approvals` is a to-many (Relation{Many}) field — not supported.
        let source = r#"schema Document {
            approvals: -> Approval[]
            status: enum("draft", "closed") @require("related.approvals.state == 'granted'", "x")
        }"#;
        let errs = parse(source).unwrap_err();
        assert_eq!(errs.len(), 1);
        match &errs[0] {
            DslError::CrossEntityReadToMany { relation, .. } => {
                assert_eq!(relation, "approvals");
            }
            other => panic!("expected CrossEntityReadToMany, got {other:?}"),
        }
    }

    #[test]
    fn cross_entity_read_over_non_relation_is_rejected() {
        // `status` is an enum, not a relation.
        let source = r#"schema Document {
            status: enum("draft", "closed") @require("related.status.x == 1", "x")
        }"#;
        let errs = parse(source).unwrap_err();
        assert_eq!(errs.len(), 1);
        match &errs[0] {
            DslError::CrossEntityReadUnknownRelation { relation, .. } => {
                assert_eq!(relation, "status");
            }
            other => panic!("expected CrossEntityReadUnknownRelation, got {other:?}"),
        }
    }

    #[test]
    fn cross_entity_read_over_undeclared_field_is_rejected() {
        let source = r#"schema Document {
            status: enum("draft", "closed") @require("related.nope.x == 1", "x")
        }"#;
        let errs = parse(source).unwrap_err();
        assert_eq!(errs.len(), 1);
        assert!(matches!(
            &errs[0],
            DslError::CrossEntityReadUnknownRelation { relation, .. } if relation == "nope"
        ));
    }

    // -- @export / @exportable --

    #[test]
    fn parse_export_full() {
        let schema = parse_one(
            r#"@export(formats: [csv, ndjson, xlsx], bundle_files: false, max_rows: 100000)
            schema Report {
                title: text @exportable
            }"#,
        );
        let export = schema
            .annotations
            .iter()
            .find_map(|a| match a {
                Annotation::Export {
                    formats,
                    bundle_files,
                    max_rows,
                } => Some((formats.clone(), *bundle_files, *max_rows)),
                _ => None,
            })
            .expect("expected @export annotation");
        assert_eq!(
            export.0,
            vec![ExportFormat::Csv, ExportFormat::Ndjson, ExportFormat::Xlsx]
        );
        assert!(!export.1);
        assert_eq!(export.2, 100_000);
    }

    #[test]
    fn parse_export_zip_and_bundle_files_true() {
        let schema = parse_one(
            r#"@export(formats: [zip], bundle_files: true, max_rows: 10)
            schema Report { title: text @exportable }"#,
        );
        assert!(schema.annotations.iter().any(|a| matches!(
            a,
            Annotation::Export { formats, bundle_files, max_rows }
                if *formats == vec![ExportFormat::Zip] && *bundle_files && *max_rows == 10
        )));
    }

    #[test]
    fn parse_export_bundle_files_defaults_false() {
        let schema = parse_one(
            r#"@export(formats: [csv], max_rows: 5)
            schema Report { title: text @exportable }"#,
        );
        assert!(schema.annotations.iter().any(|a| matches!(
            a,
            Annotation::Export { bundle_files, .. } if !*bundle_files
        )));
    }

    #[test]
    fn parse_export_rejects_unknown_format() {
        let errs = parse(
            r#"@export(formats: [csv, yaml], max_rows: 5)
            schema Report { title: text }"#,
        )
        .unwrap_err();
        assert!(matches!(
            &errs[0],
            DslError::UnknownExportFormat { value, .. } if value == "yaml"
        ));
    }

    #[test]
    fn parse_export_rejects_empty_formats() {
        let errs = parse(
            r#"@export(formats: [], max_rows: 5)
            schema Report { title: text }"#,
        )
        .unwrap_err();
        assert!(matches!(&errs[0], DslError::EmptyExportFormats { .. }));
    }

    #[test]
    fn parse_export_rejects_missing_max_rows() {
        let errs = parse(
            r#"@export(formats: [csv])
            schema Report { title: text }"#,
        )
        .unwrap_err();
        assert!(matches!(
            &errs[0],
            DslError::MissingExportParam { param, .. } if *param == "max_rows"
        ));
    }

    #[test]
    fn parse_export_rejects_missing_formats() {
        let errs = parse(
            r#"@export(max_rows: 5)
            schema Report { title: text }"#,
        )
        .unwrap_err();
        assert!(matches!(
            &errs[0],
            DslError::MissingExportParam { param, .. } if *param == "formats"
        ));
    }

    #[test]
    fn parse_export_rejects_unknown_param() {
        let errs = parse(
            r#"@export(formats: [csv], max_rows: 5, frequency: 3)
            schema Report { title: text }"#,
        )
        .unwrap_err();
        assert!(matches!(&errs[0], DslError::UnexpectedToken { .. }));
    }

    #[test]
    fn parse_exportable_bare() {
        let schema = parse_one(
            r#"@export(formats: [csv], max_rows: 5)
            schema Report { title: text @exportable }"#,
        );
        assert!(schema.fields[0]
            .annotations
            .iter()
            .any(|a| matches!(a, FieldAnnotation::Exportable { flatten: None })));
    }

    #[test]
    fn parse_exportable_flatten_json() {
        let schema = parse_one(
            r#"@export(formats: [ndjson], max_rows: 5)
            schema Report { tags: text[] @exportable(flatten: json) }"#,
        );
        assert!(schema.fields[0].annotations.iter().any(|a| matches!(
            a,
            FieldAnnotation::Exportable {
                flatten: Some(ExportFlatten::Json)
            }
        )));
    }

    #[test]
    fn parse_exportable_rejects_unknown_flatten() {
        let errs = parse(
            r#"@export(formats: [csv], max_rows: 5)
            schema Report { title: text @exportable(flatten: xml) }"#,
        )
        .unwrap_err();
        assert!(matches!(
            &errs[0],
            DslError::UnknownExportFlatten { value, .. } if value == "xml"
        ));
    }

    #[test]
    fn exportable_without_export_is_rejected_fail_closed() {
        let errs = parse("schema Report { title: text @exportable }").unwrap_err();
        assert_eq!(errs.len(), 1);
        match &errs[0] {
            DslError::ExportableWithoutExport {
                field,
                schema,
                line,
                column,
                ..
            } => {
                assert_eq!(field, "title");
                assert_eq!(schema, "Report");
                // The `@exportable` annotation sits on the single source line at
                // the documented column of its bare identifier (after the `@`).
                assert_eq!(*line, 1);
                assert_eq!(*column, 30);
            }
            other => panic!("expected ExportableWithoutExport, got {other:?}"),
        }
    }

    #[test]
    fn exportable_without_export_reports_first_offender_line() {
        let source = "@version(1)\nschema Report {\n    title: text @exportable\n}";
        let errs = parse(source).unwrap_err();
        match &errs[0] {
            DslError::ExportableWithoutExport { line, .. } => assert_eq!(*line, 3),
            other => panic!("expected ExportableWithoutExport, got {other:?}"),
        }
    }

    #[test]
    fn exportable_inside_composite_is_rejected() {
        let source = r#"@export(formats: [csv], max_rows: 5)
        schema Report {
            meta: composite {
                note: text @exportable
            }
        }"#;
        let errs = parse(source).unwrap_err();
        assert!(matches!(
            &errs[0],
            DslError::ExportableWithoutExport { field, .. } if field == "note"
        ));
    }

    #[test]
    fn export_annotation_display_roundtrips_through_parse() {
        let schema = parse_one(
            r#"@export(formats: [csv, zip], bundle_files: true, max_rows: 42)
            schema Report { title: text @exportable }"#,
        );
        let export = schema
            .annotations
            .iter()
            .find(|a| matches!(a, Annotation::Export { .. }))
            .expect("expected @export");
        assert_eq!(
            export.to_string(),
            "@export(formats: [csv, zip], bundle_files: true, max_rows: 42)"
        );
    }
}
