//! Property-based (`proptest`) differential fuzzing suites for `schema-forge-sqlite`.
//!
//! 1. Differential Query / Filter / Sort / Pagination / Aggregate Fuzzer:
//!    compares `SqliteBackend::{query, count, aggregate}` against an independent
//!    pure-Rust 3-valued Kleene logic (`TriBool`) reference evaluator across
//!    random schemas (`Text`, `Integer`, `Float`, `Boolean`, `DateTime`, `Enum`,
//!    `Duration`, `Bytes`, `Array(Text)` [including column named `"value"`],
//!    `Relation(Many)`, `Composite` with nested `DateTime`/`Duration`/`Bytes`/
//!    `Array`, and optional `_tenant`), nasty edge-case rows, nested `Filter`
//!    ASTs (including 3-valued `NULL` inside `Not` and `In`), dotted sorting,
//!    pagination, projections, and top-level + dotted aggregates.
//! 2. Differential Cedar Read Certification Fuzzer:
//!    compares `SqliteBackend::query_cedar_compatible` against the pure-Rust
//!    reference evaluator across random tenant scopes (`Unrestricted`,
//!    `TenantMembers`, root/child/legacy `_tenant`) and filters/sorts/pages.
//! 3. Random Multi-Step Migration Sequence Fuzzer:
//!    evolves populated `:memory:` and WAL file databases through random 3–6-step
//!    `DiffEngine::diff` chains (add/remove/rename/re-add-same-name/index/unique/
//!    default/required/type-change/enum-narrowing/relations/tenancy-toggle/
//!    coalesced batches/standalone `apply_migration`), asserting
//!    `PRAGMA integrity_check == "ok"`, empty `PRAGMA foreign_key_check`, exact
//!    row semantics (or atomic rollback), and post-migration CRUD.

mod support;

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, TimeDelta, Utc};
use proptest::prelude::*;
use schema_forge_backend::auth::CedarReadScope;
use schema_forge_backend::{Entity, EntityStore, SchemaBackend};
use schema_forge_core::migration::{DiffEngine, MigrationStep, ValueTransform};
use schema_forge_core::query::{AggregateOp, AggregateQuery, FieldPath, Filter, Query, SortOrder};
use schema_forge_core::types::{
    Annotation, BytesConstraints, Cardinality, DefaultValue, DynamicValue, EntityId, EnumVariants,
    FieldAnnotation, FieldDefinition, FieldModifier, FieldName, FieldType, FloatConstraints,
    IntegerConstraints, SchemaDefinition, SchemaId, SchemaName, TenantKind, TextConstraints,
};
use schema_forge_sqlite::{sqlx, SqliteBackend};

use support::{exec_bind, exec_raw, install_schema, wal_backend};

fn proptest_cfg(cases: u32) -> ProptestConfig {
    ProptestConfig {
        cases,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

// ===========================================================================
// Shared Value Helpers & Pure-Rust 3-Valued Reference Evaluator
// ===========================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TriBool {
    True,
    False,
    Unknown,
}

impl TriBool {
    fn from_bool(b: bool) -> Self {
        if b {
            Self::True
        } else {
            Self::False
        }
    }

    fn not(self) -> Self {
        match self {
            Self::True => Self::False,
            Self::False => Self::True,
            Self::Unknown => Self::Unknown,
        }
    }

    fn and(self, other: Self) -> Self {
        match (self, other) {
            (Self::False, _) | (_, Self::False) => Self::False,
            (Self::True, Self::True) => Self::True,
            _ => Self::Unknown,
        }
    }

    fn or(self, other: Self) -> Self {
        match (self, other) {
            (Self::True, _) | (_, Self::True) => Self::True,
            (Self::False, Self::False) => Self::False,
            _ => Self::Unknown,
        }
    }
}

fn parse_utc(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}

fn resolve_entity_path(entity: &Entity, path: &FieldPath) -> DynamicValue {
    let segs = path.segments();
    if segs.len() == 1 {
        if segs[0] == "id" {
            return DynamicValue::Text(entity.id.as_str().to_string());
        }
        return entity
            .fields
            .get(&segs[0])
            .cloned()
            .unwrap_or(DynamicValue::Null);
    }
    let mut current = match entity.fields.get(&segs[0]) {
        Some(v) => v,
        None => return DynamicValue::Null,
    };
    for seg in &segs[1..] {
        match current {
            DynamicValue::Composite(map) | DynamicValue::Map(map) => match map.get(seg.as_str()) {
                Some(next) => current = next,
                None => return DynamicValue::Null,
            },
            _ => return DynamicValue::Null,
        }
    }
    current.clone()
}

/// Normalize a `DynamicValue` into its comparable SQLite representation so
/// dotted `json_extract(...)` and top-level columns use exact backend semantics.
#[derive(Debug, Clone, PartialEq)]
enum RefScalar {
    Null,
    Int(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

fn to_ref_scalar(val: &DynamicValue, dotted: bool) -> RefScalar {
    match val {
        DynamicValue::Null => RefScalar::Null,
        DynamicValue::Integer(i) => RefScalar::Int(*i),
        DynamicValue::Float(f) => RefScalar::Real(*f),
        DynamicValue::Boolean(b) => RefScalar::Int(i64::from(*b)),
        DynamicValue::Text(s) | DynamicValue::Enum(s) => RefScalar::Text(s.clone()),
        DynamicValue::Ref(id) => RefScalar::Text(id.as_str().to_string()),
        DynamicValue::DateTime(dt) => {
            RefScalar::Text(schema_forge_sqlite::value::format_datetime(dt))
        }
        DynamicValue::Duration(d) => {
            if dotted {
                RefScalar::Text(schema_forge_core::types::format_go_duration(d))
            } else {
                RefScalar::Int(d.num_nanoseconds().unwrap())
            }
        }
        DynamicValue::Bytes(b) => {
            if dotted {
                RefScalar::Text(schema_forge_core::types::encode_standard(b))
            } else {
                RefScalar::Blob(b.clone())
            }
        }
        other => RefScalar::Text(format!("{other:?}")),
    }
}

fn cmp_ref_scalar(a: &RefScalar, b: &RefScalar) -> Ordering {
    match (a, b) {
        (RefScalar::Null, RefScalar::Null) => Ordering::Equal,
        (RefScalar::Int(x), RefScalar::Int(y)) => x.cmp(y),
        (RefScalar::Real(x), RefScalar::Real(y)) => x.total_cmp(y),
        (RefScalar::Int(x), RefScalar::Real(y)) => (*x as f64).total_cmp(y),
        (RefScalar::Real(x), RefScalar::Int(y)) => x.total_cmp(&(*y as f64)),
        (RefScalar::Text(x), RefScalar::Text(y)) => x.as_bytes().cmp(y.as_bytes()),
        (RefScalar::Blob(x), RefScalar::Blob(y)) => x.cmp(y),
        _ => panic!("incomparable reference scalars: {a:?} vs {b:?}"),
    }
}

fn resolve_schema_field_type<'a>(
    path: &FieldPath,
    schema: &'a SchemaDefinition,
) -> Option<&'a FieldType> {
    let segs = path.segments();
    let mut current = &schema.field(&segs[0])?.field_type;
    for seg in &segs[1..] {
        current = match current {
            FieldType::Composite(fields) => {
                &fields
                    .iter()
                    .find(|f| f.name.as_str() == seg.as_str())?
                    .field_type
            }
            FieldType::Map { value, .. } => value.as_ref(),
            _ => return None,
        };
    }
    Some(current)
}

fn is_array_path(path: &FieldPath, schema: &SchemaDefinition) -> bool {
    matches!(
        resolve_schema_field_type(path, schema),
        Some(
            FieldType::Array(_)
                | FieldType::Relation {
                    cardinality: Cardinality::Many,
                    ..
                }
        )
    )
}

fn eval_filter(entity: &Entity, filter: &Filter, schema: &SchemaDefinition) -> TriBool {
    match filter {
        Filter::Eq {
            path,
            value: DynamicValue::Null,
        } => TriBool::from_bool(matches!(
            resolve_entity_path(entity, path),
            DynamicValue::Null
        )),
        Filter::Ne {
            path,
            value: DynamicValue::Null,
        } => TriBool::from_bool(!matches!(
            resolve_entity_path(entity, path),
            DynamicValue::Null
        )),
        Filter::Eq { path, value } => eval_cmp(entity, path, value, |o| o == Ordering::Equal),
        Filter::Ne { path, value } => {
            // SQLite `IS NOT`: NULL IS NOT non_null => TRUE (never Unknown).
            let dotted = !path.is_simple();
            let lhs = to_ref_scalar(&resolve_entity_path(entity, path), dotted);
            let rhs = to_ref_scalar(value, dotted);
            if matches!(lhs, RefScalar::Null) {
                TriBool::True
            } else {
                TriBool::from_bool(cmp_ref_scalar(&lhs, &rhs) != Ordering::Equal)
            }
        }
        Filter::Gt { path, value } => eval_cmp(entity, path, value, |o| o == Ordering::Greater),
        Filter::Gte { path, value } => eval_cmp(entity, path, value, |o| o != Ordering::Less),
        Filter::Lt { path, value } => eval_cmp(entity, path, value, |o| o == Ordering::Less),
        Filter::Lte { path, value } => eval_cmp(entity, path, value, |o| o != Ordering::Greater),
        Filter::Contains { path, value } => {
            let v = resolve_entity_path(entity, path);
            if is_array_path(path, schema) {
                // `EXISTS (SELECT 1 FROM json_each(...) WHERE value = ?)` returns FALSE on NULL.
                match v {
                    DynamicValue::Array(items) => TriBool::from_bool(items.iter().any(|item| {
                        matches!(item, DynamicValue::Text(s) | DynamicValue::Enum(s) if s == value)
                    })),
                    DynamicValue::RefArray(ids) => {
                        TriBool::from_bool(ids.iter().any(|id| id.as_str() == value))
                    }
                    _ => TriBool::False,
                }
            } else {
                match v {
                    DynamicValue::Null => TriBool::Unknown,
                    DynamicValue::Text(s) | DynamicValue::Enum(s) => {
                        TriBool::from_bool(s.contains(value.as_str()))
                    }
                    other => panic!("unexpected Contains target {other:?}"),
                }
            }
        }
        Filter::StartsWith { path, value } => match resolve_entity_path(entity, path) {
            DynamicValue::Null => TriBool::Unknown,
            DynamicValue::Text(s) | DynamicValue::Enum(s) => {
                TriBool::from_bool(s.starts_with(value.as_str()))
            }
            other => panic!("unexpected StartsWith target {other:?}"),
        },
        Filter::In { path, values } => {
            if values.is_empty() {
                return TriBool::False;
            }
            let dotted = !path.is_simple();
            let lhs = to_ref_scalar(&resolve_entity_path(entity, path), dotted);
            if matches!(lhs, RefScalar::Null) {
                return TriBool::Unknown;
            }
            let mut saw_null = false;
            for v in values {
                let rhs = to_ref_scalar(v, dotted);
                if matches!(rhs, RefScalar::Null) {
                    saw_null = true;
                } else if cmp_ref_scalar(&lhs, &rhs) == Ordering::Equal {
                    return TriBool::True;
                }
            }
            if saw_null {
                TriBool::Unknown
            } else {
                TriBool::False
            }
        }
        Filter::And { filters } => filters.iter().fold(TriBool::True, |acc, f| {
            acc.and(eval_filter(entity, f, schema))
        }),
        Filter::Or { filters } => filters.iter().fold(TriBool::False, |acc, f| {
            acc.or(eval_filter(entity, f, schema))
        }),
        Filter::Not { filter } => eval_filter(entity, filter, schema).not(),
        _ => TriBool::True,
    }
}

fn eval_cmp(
    entity: &Entity,
    path: &FieldPath,
    value: &DynamicValue,
    pred: impl FnOnce(Ordering) -> bool,
) -> TriBool {
    let dotted = !path.is_simple();
    let lhs = to_ref_scalar(&resolve_entity_path(entity, path), dotted);
    let rhs = to_ref_scalar(value, dotted);
    if matches!(lhs, RefScalar::Null) || matches!(rhs, RefScalar::Null) {
        return TriBool::Unknown;
    }
    TriBool::from_bool(pred(cmp_ref_scalar(&lhs, &rhs)))
}

fn eval_query_ref(
    rows: &[Entity],
    query: &Query,
    schema: &SchemaDefinition,
) -> (Vec<Entity>, Option<usize>) {
    let mut matched: Vec<Entity> = rows
        .iter()
        .filter(|e| {
            query
                .filter
                .as_ref()
                .is_none_or(|f| eval_filter(e, f, schema) == TriBool::True)
        })
        .cloned()
        .collect();
    let total = if query.include_total {
        Some(matched.len())
    } else {
        None
    };

    let sort = query.deterministic_sort();
    if !sort.is_empty() {
        matched.sort_by(|a, b| {
            for (path, order) in &sort {
                let dotted = !path.is_simple();
                let va = to_ref_scalar(&resolve_entity_path(a, path), dotted);
                let vb = to_ref_scalar(&resolve_entity_path(b, path), dotted);
                let ord = match (&va, &vb, order) {
                    (RefScalar::Null, RefScalar::Null, _) => Ordering::Equal,
                    // PostgreSQL & SQLite query.rs parity: ASC NULLS LAST, DESC NULLS FIRST.
                    (RefScalar::Null, _, SortOrder::Ascending) => Ordering::Greater,
                    (_, RefScalar::Null, SortOrder::Ascending) => Ordering::Less,
                    (RefScalar::Null, _, SortOrder::Descending) => Ordering::Less,
                    (_, RefScalar::Null, SortOrder::Descending) => Ordering::Greater,
                    (_, _, SortOrder::Ascending) => cmp_ref_scalar(&va, &vb),
                    (_, _, SortOrder::Descending) => cmp_ref_scalar(&vb, &va),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            Ordering::Equal
        });
    }

    let offset = query.offset.unwrap_or(0);
    let page: Vec<Entity> = matched
        .into_iter()
        .skip(offset)
        .take(query.limit.unwrap_or(usize::MAX))
        .map(|mut e| {
            if let Some(proj) = &query.projection {
                let keep: BTreeSet<&str> = proj.iter().map(String::as_str).collect();
                e.fields.retain(|k, _| keep.contains(k.as_str()));
            }
            e
        })
        .collect();

    (page, total)
}

fn eval_aggregate_ref(
    rows: &[Entity],
    agg: &AggregateQuery,
    schema: &SchemaDefinition,
) -> Vec<f64> {
    let matched: Vec<&Entity> = rows
        .iter()
        .filter(|e| {
            agg.filter
                .as_ref()
                .is_none_or(|f| eval_filter(e, f, schema) == TriBool::True)
        })
        .collect();

    agg.ops
        .iter()
        .map(|op| match op {
            AggregateOp::Count => matched.len() as f64,
            AggregateOp::Sum { field } => {
                let mut int_sum: i128 = 0;
                let mut float_sum = 0.0_f64;
                for e in &matched {
                    match resolve_entity_path(e, field) {
                        DynamicValue::Integer(i) => int_sum += i128::from(i),
                        DynamicValue::Float(f) => float_sum += f,
                        _ => {}
                    }
                }
                int_sum as f64 + float_sum
            }
            AggregateOp::Avg { field } => {
                let mut int_sum: i128 = 0;
                let mut float_sum = 0.0_f64;
                let mut count = 0usize;
                for e in &matched {
                    match resolve_entity_path(e, field) {
                        DynamicValue::Integer(i) => {
                            int_sum += i128::from(i);
                            count += 1;
                        }
                        DynamicValue::Float(f) => {
                            float_sum += f;
                            count += 1;
                        }
                        _ => {}
                    }
                }
                if count == 0 {
                    0.0
                } else {
                    (int_sum as f64 + float_sum) / count as f64
                }
            }
            _ => matched.len() as f64,
        })
        .collect()
}

fn assert_float_close(actual: f64, expected: f64, label: &str) {
    let tol = 1e-9 * expected.abs().max(1.0);
    assert!(
        (actual - expected).abs() <= tol,
        "{label}: actual={actual} expected={expected} tol={tol}"
    );
}

// ===========================================================================
// Suite 1: Differential Query / Filter / Sort / Pagination / Aggregate Fuzzer
// ===========================================================================

const TEXT_SAMPLES: &[&str] = &[
    "",
    "a",
    "A",
    "alpha",
    "ALPHA",
    "%_%\\",
    "A%_\\tail",
    "a'b\"c",
    "café",
    "日本語",
    "a\u{D7FF}x",
    "a\u{10FFFF}x",
    "\u{10FFFF}",
];

const INT_SAMPLES: &[i64] = &[
    i64::MIN,
    i64::MIN + 1,
    -100,
    -1,
    0,
    1,
    42,
    i64::MAX - 1,
    i64::MAX,
];
const FLT_SAMPLES: &[f64] = &[-1024.5, -1.25, 0.0, 0.5, 1.25, 42.0, 1024.5];
const ENUM_SAMPLES: &[&str] = &["alpha", "beta", "gamma"];
const TS_SAMPLES: &[&str] = &[
    "0001-01-01T00:00:00Z",
    "1970-01-01T00:00:00Z",
    "2026-01-01T00:00:00Z",
    "2026-01-01T00:00:00.000000001Z",
    "2026-01-01T00:00:00.5Z",
    "2026-01-01T02:00:00+02:00",
    "2026-01-01T00:00:01Z",
    "9999-12-31T23:59:59.999999999Z",
];
const DUR_NANOS_SAMPLES: &[i64] = &[
    -5_000_000_123,
    0,
    100_000_000,
    330_000_000_000,
    7_200_000_000_000,
];
const BYTES_SAMPLES: &[&[u8]] = &[&[], &[0], &[0, 1, 255], &[9, 8, 7], &[255, 254]];
const TAG_SAMPLES: &[&str] = &["vip", "VIP", "beta", "%_%\\", "café", "rust"];
const TENANT_SAMPLES: &[&str] = &["org_a", "org_b", "ORG_A"];
const REF_ID_SAMPLES: &[&str] = &[
    "tag_01h455vb4pex5vsknk084sn02q",
    "tag_01h455vb4pex5vsknk084sn02r",
    "tag_01h455vb4pex5vsknk084sn02s",
];

#[derive(Debug, Clone)]
struct QuerySchemaCfg {
    array_named_value: bool,
    tenanted: bool,
    req_txt: bool,
    req_num: bool,
    req_flag: bool,
}

impl QuerySchemaCfg {
    fn array_col(&self) -> &'static str {
        if self.array_named_value {
            "value"
        } else {
            "tags"
        }
    }

    fn build(&self) -> SchemaDefinition {
        let mut txt_mods = vec![FieldModifier::Indexed];
        if self.req_txt {
            txt_mods.push(FieldModifier::Required);
        }
        let mut num_mods = Vec::new();
        if self.req_num {
            num_mods.push(FieldModifier::Required);
        }
        let mut flag_mods = Vec::new();
        if self.req_flag {
            flag_mods.push(FieldModifier::Required);
        }
        let f = |name, ft| FieldDefinition::new(FieldName::new(name).unwrap(), ft);
        let text = || FieldType::Text(TextConstraints::unconstrained());
        let int = || FieldType::Integer(IntegerConstraints::unconstrained());

        let mut annotations = Vec::new();
        if self.tenanted {
            annotations.push(Annotation::Tenant(TenantKind::Child {
                parent: SchemaName::new("Org").unwrap(),
            }));
        }

        SchemaDefinition::new(
            SchemaId::new(),
            SchemaName::new("FuzzItem").unwrap(),
            vec![
                FieldDefinition::with_modifiers(
                    FieldName::new("txt").unwrap(),
                    FieldType::Text(TextConstraints::with_max_length(64)),
                    txt_mods,
                ),
                FieldDefinition::with_modifiers(FieldName::new("num").unwrap(), int(), num_mods),
                f("flt", FieldType::Float(FloatConstraints::unconstrained())),
                FieldDefinition::with_modifiers(
                    FieldName::new("flag").unwrap(),
                    FieldType::Boolean,
                    flag_mods,
                ),
                f("ts", FieldType::DateTime),
                f(
                    "status",
                    FieldType::Enum(
                        EnumVariants::new(ENUM_SAMPLES.iter().map(|s| (*s).to_string()).collect())
                            .unwrap(),
                    ),
                ),
                f("dur", FieldType::Duration),
                f("raw", FieldType::Bytes(BytesConstraints::with_max_size(16))),
                f(self.array_col(), FieldType::Array(Box::new(text()))),
                f(
                    "refs",
                    FieldType::Relation {
                        target: SchemaName::new("Tag").unwrap(),
                        cardinality: Cardinality::Many,
                    },
                ),
                f(
                    "meta",
                    FieldType::Composite(vec![
                        f("label", text()),
                        f("score", int()),
                        f("at", FieldType::DateTime),
                        f("ttl", FieldType::Duration),
                        f("bin", FieldType::Bytes(BytesConstraints::with_max_size(16))),
                        f("active", FieldType::Boolean),
                        f("items", FieldType::Array(Box::new(text()))),
                    ]),
                ),
            ],
            annotations,
        )
        .unwrap()
    }
}

#[derive(Debug, Clone)]
struct MetaSeed {
    label: Option<usize>,
    score: Option<usize>,
    at: Option<usize>,
    ttl: Option<usize>,
    bin: Option<usize>,
    active: Option<bool>,
    items: Option<Vec<usize>>,
}

#[derive(Debug, Clone)]
struct RowSeed {
    txt: Option<usize>,
    num: Option<usize>,
    flt: Option<usize>,
    flag: Option<bool>,
    ts: Option<usize>,
    status: Option<usize>,
    dur: Option<usize>,
    raw: Option<usize>,
    tags: Option<Vec<usize>>,
    refs: Option<Vec<usize>>,
    meta: Option<MetaSeed>,
    tenant: Option<usize>,
}

fn arb_opt_idx(bound: usize) -> impl Strategy<Value = Option<usize>> {
    prop_oneof![1 => Just(None), 3 => (0..bound).prop_map(Some)]
}

fn arb_meta_seed() -> impl Strategy<Value = MetaSeed> {
    (
        arb_opt_idx(TEXT_SAMPLES.len()),
        arb_opt_idx(INT_SAMPLES.len()),
        arb_opt_idx(TS_SAMPLES.len()),
        arb_opt_idx(DUR_NANOS_SAMPLES.len()),
        arb_opt_idx(BYTES_SAMPLES.len()),
        prop_oneof![1 => Just(None), 3 => any::<bool>().prop_map(Some)],
        prop_oneof![
            1 => Just(None),
            3 => prop::collection::vec(0..TAG_SAMPLES.len(), 0..=2).prop_map(Some),
        ],
    )
        .prop_map(|(label, score, at, ttl, bin, active, items)| MetaSeed {
            label,
            score,
            at,
            ttl,
            bin,
            active,
            items,
        })
}

fn arb_row_seed() -> impl Strategy<Value = RowSeed> {
    (
        arb_opt_idx(TEXT_SAMPLES.len()),
        arb_opt_idx(INT_SAMPLES.len()),
        arb_opt_idx(FLT_SAMPLES.len()),
        prop_oneof![1 => Just(None), 3 => any::<bool>().prop_map(Some)],
        arb_opt_idx(TS_SAMPLES.len()),
        arb_opt_idx(ENUM_SAMPLES.len()),
        arb_opt_idx(DUR_NANOS_SAMPLES.len()),
        arb_opt_idx(BYTES_SAMPLES.len()),
        prop_oneof![
            1 => Just(None),
            3 => prop::collection::vec(0..TAG_SAMPLES.len(), 0..=3).prop_map(Some),
        ],
        prop_oneof![
            1 => Just(None),
            3 => prop::collection::vec(0..REF_ID_SAMPLES.len(), 0..=2).prop_map(Some),
        ],
        prop_oneof![1 => Just(None), 3 => arb_meta_seed().prop_map(Some)],
        arb_opt_idx(TENANT_SAMPLES.len()),
    )
        .prop_map(
            |(txt, num, flt, flag, ts, status, dur, raw, tags, refs, meta, tenant)| RowSeed {
                txt,
                num,
                flt,
                flag,
                ts,
                status,
                dur,
                raw,
                tags,
                refs,
                meta,
                tenant,
            },
        )
}

impl RowSeed {
    fn to_fields(&self, cfg: &QuerySchemaCfg) -> BTreeMap<String, DynamicValue> {
        let mut fields = BTreeMap::new();
        let txt_idx = if cfg.req_txt {
            Some(self.txt.unwrap_or(0))
        } else {
            self.txt
        };
        if let Some(i) = txt_idx {
            fields.insert("txt".into(), DynamicValue::Text(TEXT_SAMPLES[i].into()));
        }
        let num_idx = if cfg.req_num {
            Some(self.num.unwrap_or(0))
        } else {
            self.num
        };
        if let Some(i) = num_idx {
            fields.insert("num".into(), DynamicValue::Integer(INT_SAMPLES[i]));
        }
        if let Some(i) = self.flt {
            fields.insert("flt".into(), DynamicValue::Float(FLT_SAMPLES[i]));
        }
        let flag_val = if cfg.req_flag {
            Some(self.flag.unwrap_or(false))
        } else {
            self.flag
        };
        if let Some(b) = flag_val {
            fields.insert("flag".into(), DynamicValue::Boolean(b));
        }
        if let Some(i) = self.ts {
            fields.insert(
                "ts".into(),
                DynamicValue::DateTime(parse_utc(TS_SAMPLES[i])),
            );
        }
        if let Some(i) = self.status {
            fields.insert("status".into(), DynamicValue::Enum(ENUM_SAMPLES[i].into()));
        }
        if let Some(i) = self.dur {
            fields.insert(
                "dur".into(),
                DynamicValue::Duration(TimeDelta::nanoseconds(DUR_NANOS_SAMPLES[i])),
            );
        }
        if let Some(i) = self.raw {
            fields.insert("raw".into(), DynamicValue::Bytes(BYTES_SAMPLES[i].to_vec()));
        }
        if let Some(tag_idxs) = &self.tags {
            fields.insert(
                cfg.array_col().into(),
                DynamicValue::Array(
                    tag_idxs
                        .iter()
                        .map(|&i| DynamicValue::Text(TAG_SAMPLES[i].into()))
                        .collect(),
                ),
            );
        }
        if let Some(ref_idxs) = &self.refs {
            fields.insert(
                "refs".into(),
                DynamicValue::RefArray(
                    ref_idxs
                        .iter()
                        .map(|&i| EntityId::parse(REF_ID_SAMPLES[i]).unwrap())
                        .collect(),
                ),
            );
        }
        if let Some(meta) = &self.meta {
            let mut m = BTreeMap::new();
            m.insert(
                "label".into(),
                meta.label.map_or(DynamicValue::Null, |i| {
                    DynamicValue::Text(TEXT_SAMPLES[i].into())
                }),
            );
            m.insert(
                "score".into(),
                meta.score.map_or(DynamicValue::Null, |i| {
                    DynamicValue::Integer(INT_SAMPLES[i])
                }),
            );
            m.insert(
                "at".into(),
                meta.at.map_or(DynamicValue::Null, |i| {
                    DynamicValue::DateTime(parse_utc(TS_SAMPLES[i]))
                }),
            );
            m.insert(
                "ttl".into(),
                meta.ttl.map_or(DynamicValue::Null, |i| {
                    DynamicValue::Duration(TimeDelta::nanoseconds(DUR_NANOS_SAMPLES[i]))
                }),
            );
            m.insert(
                "bin".into(),
                meta.bin.map_or(DynamicValue::Null, |i| {
                    DynamicValue::Bytes(BYTES_SAMPLES[i].to_vec())
                }),
            );
            m.insert(
                "active".into(),
                meta.active
                    .map_or(DynamicValue::Null, DynamicValue::Boolean),
            );
            m.insert(
                "items".into(),
                meta.items.as_ref().map_or(DynamicValue::Null, |idxs| {
                    DynamicValue::Array(
                        idxs.iter()
                            .map(|&i| DynamicValue::Text(TAG_SAMPLES[i].into()))
                            .collect(),
                    )
                }),
            );
            fields.insert("meta".into(), DynamicValue::Composite(m));
        }
        fields
    }
}

fn arb_cmp_op() -> impl Strategy<Value = u8> {
    0u8..6
}

fn make_cmp(op: u8, path: FieldPath, val: DynamicValue) -> Filter {
    match op {
        0 => Filter::eq(path, val),
        1 => Filter::ne(path, val),
        2 => Filter::gt(path, val),
        3 => Filter::gte(path, val),
        4 => Filter::lt(path, val),
        _ => Filter::lte(path, val),
    }
}

fn arb_leaf_filter(array_col: &'static str, tenanted: bool) -> BoxedStrategy<Filter> {
    let mut choices: Vec<BoxedStrategy<Filter>> = vec![
        // IsNull / IsNotNull across top-level & dotted paths
        (
            prop::sample::select(vec![
                "txt",
                "num",
                "flt",
                "flag",
                "ts",
                "status",
                "dur",
                "raw",
                array_col,
                "refs",
                "meta",
                "meta.label",
                "meta.score",
                "meta.at",
                "meta.ttl",
                "meta.bin",
                "meta.active",
                "meta.items",
            ]),
            any::<bool>(),
        )
            .prop_map(|(p, is_null)| {
                let path = FieldPath::parse(p).unwrap();
                if is_null {
                    Filter::eq(path, DynamicValue::Null)
                } else {
                    Filter::ne(path, DynamicValue::Null)
                }
            })
            .boxed(),
        // Text comparisons + Contains + StartsWith + In (including NULL in IN-list!)
        (arb_cmp_op(), 0..TEXT_SAMPLES.len())
            .prop_map(|(op, i)| {
                make_cmp(
                    op,
                    FieldPath::single("txt"),
                    DynamicValue::Text(TEXT_SAMPLES[i].into()),
                )
            })
            .boxed(),
        (0..TEXT_SAMPLES.len())
            .prop_map(|i| Filter::contains(FieldPath::single("txt"), TEXT_SAMPLES[i]))
            .boxed(),
        (0..TEXT_SAMPLES.len())
            .prop_map(|i| Filter::starts_with(FieldPath::single("txt"), TEXT_SAMPLES[i]))
            .boxed(),
        prop::collection::vec(arb_opt_idx(TEXT_SAMPLES.len()), 0..=3)
            .prop_map(|idxs| {
                Filter::in_set(
                    FieldPath::single("txt"),
                    idxs.into_iter()
                        .map(|opt| {
                            opt.map_or(DynamicValue::Null, |i| {
                                DynamicValue::Text(TEXT_SAMPLES[i].into())
                            })
                        })
                        .collect(),
                )
            })
            .boxed(),
        // Integer comparisons + In (with optional NULL)
        (arb_cmp_op(), 0..INT_SAMPLES.len())
            .prop_map(|(op, i)| {
                make_cmp(
                    op,
                    FieldPath::single("num"),
                    DynamicValue::Integer(INT_SAMPLES[i]),
                )
            })
            .boxed(),
        prop::collection::vec(arb_opt_idx(INT_SAMPLES.len()), 0..=3)
            .prop_map(|idxs| {
                Filter::in_set(
                    FieldPath::single("num"),
                    idxs.into_iter()
                        .map(|opt| {
                            opt.map_or(DynamicValue::Null, |i| {
                                DynamicValue::Integer(INT_SAMPLES[i])
                            })
                        })
                        .collect(),
                )
            })
            .boxed(),
        // Float comparisons
        (arb_cmp_op(), 0..FLT_SAMPLES.len())
            .prop_map(|(op, i)| {
                make_cmp(
                    op,
                    FieldPath::single("flt"),
                    DynamicValue::Float(FLT_SAMPLES[i]),
                )
            })
            .boxed(),
        // Boolean Eq / Ne
        (any::<bool>(), any::<bool>())
            .prop_map(|(eq, b)| {
                if eq {
                    Filter::eq(FieldPath::single("flag"), DynamicValue::Boolean(b))
                } else {
                    Filter::ne(FieldPath::single("flag"), DynamicValue::Boolean(b))
                }
            })
            .boxed(),
        // DateTime comparisons
        (arb_cmp_op(), 0..TS_SAMPLES.len())
            .prop_map(|(op, i)| {
                make_cmp(
                    op,
                    FieldPath::single("ts"),
                    DynamicValue::DateTime(parse_utc(TS_SAMPLES[i])),
                )
            })
            .boxed(),
        // Enum Eq/Ne
        (any::<bool>(), 0..ENUM_SAMPLES.len())
            .prop_map(|(eq, i)| {
                let v = DynamicValue::Enum(ENUM_SAMPLES[i].into());
                if eq {
                    Filter::eq(FieldPath::single("status"), v)
                } else {
                    Filter::ne(FieldPath::single("status"), v)
                }
            })
            .boxed(),
        // Top-level Duration & Bytes comparisons
        (arb_cmp_op(), 0..DUR_NANOS_SAMPLES.len())
            .prop_map(|(op, i)| {
                make_cmp(
                    op,
                    FieldPath::single("dur"),
                    DynamicValue::Duration(TimeDelta::nanoseconds(DUR_NANOS_SAMPLES[i])),
                )
            })
            .boxed(),
        (arb_cmp_op(), 0..BYTES_SAMPLES.len())
            .prop_map(|(op, i)| {
                make_cmp(
                    op,
                    FieldPath::single("raw"),
                    DynamicValue::Bytes(BYTES_SAMPLES[i].to_vec()),
                )
            })
            .boxed(),
        // Array Contains (including column named `value`!) & Relation(Many) Contains
        (0..TAG_SAMPLES.len())
            .prop_map(move |i| Filter::contains(FieldPath::single(array_col), TAG_SAMPLES[i]))
            .boxed(),
        (0..REF_ID_SAMPLES.len())
            .prop_map(|i| Filter::contains(FieldPath::single("refs"), REF_ID_SAMPLES[i]))
            .boxed(),
        // Dotted Composite paths: label (cmp/contains/starts_with), score, at, ttl, bin, active, items
        (arb_cmp_op(), 0..TEXT_SAMPLES.len())
            .prop_map(|(op, i)| {
                make_cmp(
                    op,
                    FieldPath::parse("meta.label").unwrap(),
                    DynamicValue::Text(TEXT_SAMPLES[i].into()),
                )
            })
            .boxed(),
        (any::<bool>(), 0..TEXT_SAMPLES.len())
            .prop_map(|(is_contains, i)| {
                let p = FieldPath::parse("meta.label").unwrap();
                if is_contains {
                    Filter::contains(p, TEXT_SAMPLES[i])
                } else {
                    Filter::starts_with(p, TEXT_SAMPLES[i])
                }
            })
            .boxed(),
        (arb_cmp_op(), 0..INT_SAMPLES.len())
            .prop_map(|(op, i)| {
                make_cmp(
                    op,
                    FieldPath::parse("meta.score").unwrap(),
                    DynamicValue::Integer(INT_SAMPLES[i]),
                )
            })
            .boxed(),
        (arb_cmp_op(), 0..TS_SAMPLES.len())
            .prop_map(|(op, i)| {
                make_cmp(
                    op,
                    FieldPath::parse("meta.at").unwrap(),
                    DynamicValue::DateTime(parse_utc(TS_SAMPLES[i])),
                )
            })
            .boxed(),
        (0u8..3, 0..DUR_NANOS_SAMPLES.len())
            .prop_map(|(kind, i)| {
                let p = FieldPath::parse("meta.ttl").unwrap();
                let v = DynamicValue::Duration(TimeDelta::nanoseconds(DUR_NANOS_SAMPLES[i]));
                match kind {
                    0 => Filter::eq(p, v),
                    1 => Filter::ne(p, v),
                    _ => Filter::in_set(p, vec![v]),
                }
            })
            .boxed(),
        (0u8..3, 0..BYTES_SAMPLES.len())
            .prop_map(|(kind, i)| {
                let p = FieldPath::parse("meta.bin").unwrap();
                let v = DynamicValue::Bytes(BYTES_SAMPLES[i].to_vec());
                match kind {
                    0 => Filter::eq(p, v),
                    1 => Filter::ne(p, v),
                    _ => Filter::in_set(p, vec![v]),
                }
            })
            .boxed(),
        (any::<bool>(), any::<bool>())
            .prop_map(|(eq, b)| {
                let p = FieldPath::parse("meta.active").unwrap();
                if eq {
                    Filter::eq(p, DynamicValue::Boolean(b))
                } else {
                    Filter::ne(p, DynamicValue::Boolean(b))
                }
            })
            .boxed(),
        (0..TAG_SAMPLES.len())
            .prop_map(|i| Filter::contains(FieldPath::parse("meta.items").unwrap(), TAG_SAMPLES[i]))
            .boxed(),
    ];

    if tenanted {
        choices.push(
            (0u8..3, 0..TENANT_SAMPLES.len())
                .prop_map(|(kind, i)| {
                    let p = FieldPath::single("_tenant");
                    let v = DynamicValue::Text(TENANT_SAMPLES[i].into());
                    match kind {
                        0 => Filter::eq(p, v),
                        1 => Filter::ne(p, v),
                        _ => Filter::in_set(p, vec![v]),
                    }
                })
                .boxed(),
        );
    }

    proptest::strategy::Union::new(choices).boxed()
}

fn arb_filter(array_col: &'static str, tenanted: bool) -> BoxedStrategy<Filter> {
    arb_leaf_filter(array_col, tenanted)
        .prop_recursive(3, 16, 3, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..=3).prop_map(Filter::and),
                prop::collection::vec(inner.clone(), 0..=3).prop_map(Filter::or),
                inner.prop_map(Filter::negate),
            ]
        })
        .boxed()
}

#[derive(Debug, Clone)]
struct QueryPlanSeed {
    filter: Option<Filter>,
    sort: Vec<(String, SortOrder)>,
    limit: Option<usize>,
    offset: Option<usize>,
    include_total: bool,
    projection: Option<Vec<String>>,
}

fn arb_query_plan(array_col: &'static str, tenanted: bool) -> BoxedStrategy<QueryPlanSeed> {
    let sort_cols = vec![
        "txt".to_string(),
        "num".to_string(),
        "flt".to_string(),
        "flag".to_string(),
        "ts".to_string(),
        "status".to_string(),
        "dur".to_string(),
        "raw".to_string(),
        "meta.label".to_string(),
        "meta.score".to_string(),
        "meta.at".to_string(),
        "id".to_string(),
    ];
    let proj_cols = vec![
        "txt".to_string(),
        "num".to_string(),
        "ts".to_string(),
        "meta".to_string(),
        "refs".to_string(),
        array_col.to_string(),
    ];
    (
        prop_oneof![1 => Just(None), 4 => arb_filter(array_col, tenanted).prop_map(Some)],
        prop::collection::vec(
            (
                prop::sample::select(sort_cols),
                prop_oneof![Just(SortOrder::Ascending), Just(SortOrder::Descending)],
            ),
            0..=2,
        ),
        prop_oneof![
            Just(None),
            Just(Some(0)),
            Just(Some(1)),
            Just(Some(3)),
            Just(Some(15)),
        ],
        prop_oneof![
            Just(None),
            Just(Some(0)),
            Just(Some(1)),
            Just(Some(3)),
            Just(Some(20)),
        ],
        any::<bool>(),
        prop_oneof![
            3 => Just(None),
            1 => prop::collection::vec(prop::sample::select(proj_cols), 1..=3).prop_map(Some),
        ],
    )
        .prop_map(
            |(filter, sort, limit, offset, include_total, projection)| QueryPlanSeed {
                filter,
                sort,
                limit,
                offset,
                include_total,
                projection,
            },
        )
        .boxed()
}

fn arb_query_case() -> impl Strategy<Value = (QuerySchemaCfg, Vec<RowSeed>, Vec<QueryPlanSeed>)> {
    (
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(
            |(array_named_value, tenanted, req_txt, req_num, req_flag)| QuerySchemaCfg {
                array_named_value,
                tenanted,
                req_txt,
                req_num,
                req_flag,
            },
        )
        .prop_flat_map(|cfg| {
            let array_col = cfg.array_col();
            let tenanted = cfg.tenanted;
            (
                Just(cfg),
                prop::collection::vec(arb_row_seed(), 0..=10),
                prop::collection::vec(arb_query_plan(array_col, tenanted), 3..=3),
            )
        })
}

#[test]
fn differential_query_filter_sort_pagination_and_aggregates() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let mut runner = proptest::test_runner::TestRunner::new(proptest_cfg(80));
    runner
        .run(&arb_query_case(), |(cfg, row_seeds, plans)| {
            rt.block_on(async {
                let backend = SqliteBackend::connect_in_memory().await.unwrap();
                let schema = cfg.build();
                install_schema(&backend, &schema).await;

                let mut expected_rows = Vec::with_capacity(row_seeds.len());
                for seed in &row_seeds {
                    let created = backend
                        .create(&Entity::new(schema.name.clone(), seed.to_fields(&cfg)))
                        .await
                        .unwrap();
                    if cfg.tenanted {
                        let tenant = seed.tenant.map(|i| TENANT_SAMPLES[i]);
                        exec_bind(
                            &backend,
                            r#"UPDATE "FuzzItem" SET "_tenant" = ?1 WHERE "id" = ?2"#,
                            &[tenant, Some(created.id.as_str())],
                        )
                        .await;
                    }
                    let stored = backend.get(&schema.name, &created.id).await.unwrap();
                    for (k, v) in seed.to_fields(&cfg) {
                        assert_eq!(stored.field(&k), Some(&v), "round-trip mismatch on '{k}'");
                    }
                    expected_rows.push(stored);
                }

                for plan in &plans {
                    let mut q = Query::new(schema.id.clone());
                    q.filter = plan.filter.clone();
                    q.sort = plan
                        .sort
                        .iter()
                        .map(|(col, ord)| (FieldPath::parse(col).unwrap(), *ord))
                        .collect();
                    q.limit = plan.limit;
                    q.offset = plan.offset;
                    q.include_total = plan.include_total;
                    q.projection = plan.projection.clone();

                    let actual = backend.query(&q).await.unwrap();
                    let (ref_entities, ref_total) = eval_query_ref(&expected_rows, &q, &schema);

                    assert_eq!(
                        actual.total_count, ref_total,
                        "total_count mismatch for {q:?}"
                    );

                    let deterministic = !q.deterministic_sort().is_empty();
                    if deterministic {
                        let actual_ids: Vec<&EntityId> =
                            actual.entities.iter().map(|e| &e.id).collect();
                        let ref_ids: Vec<&EntityId> = ref_entities.iter().map(|e| &e.id).collect();
                        assert_eq!(actual_ids, ref_ids, "ordered ID mismatch for {q:?}");
                        for (a, r) in actual.entities.iter().zip(&ref_entities) {
                            assert_eq!(a.fields, r.fields, "fields mismatch for {}", a.id);
                        }
                    } else {
                        let actual_map: BTreeMap<EntityId, _> = actual
                            .entities
                            .into_iter()
                            .map(|e| (e.id, e.fields))
                            .collect();
                        let ref_map: BTreeMap<EntityId, _> =
                            ref_entities.into_iter().map(|e| (e.id, e.fields)).collect();
                        assert_eq!(actual_map, ref_map, "unordered entity mismatch for {q:?}");
                    }

                    let count = backend.count(&q).await.unwrap();
                    let expected_count = expected_rows
                        .iter()
                        .filter(|e| {
                            q.filter
                                .as_ref()
                                .is_none_or(|f| eval_filter(e, f, &schema) == TriBool::True)
                        })
                        .count();
                    assert_eq!(count, expected_count, "count mismatch for {q:?}");

                    // Aggregates on both top-level columns and dotted Composite JSON paths.
                    let mut agg = AggregateQuery::new(schema.id.clone())
                        .with_op(AggregateOp::Count)
                        .with_op(AggregateOp::Sum {
                            field: FieldPath::single("num"),
                        })
                        .with_op(AggregateOp::Avg {
                            field: FieldPath::single("num"),
                        })
                        .with_op(AggregateOp::Sum {
                            field: FieldPath::single("flt"),
                        })
                        .with_op(AggregateOp::Avg {
                            field: FieldPath::single("flt"),
                        })
                        .with_op(AggregateOp::Sum {
                            field: FieldPath::parse("meta.score").unwrap(),
                        })
                        .with_op(AggregateOp::Avg {
                            field: FieldPath::parse("meta.score").unwrap(),
                        });
                    agg.filter = plan.filter.clone();
                    let actual_agg = backend.aggregate(&agg).await.unwrap();
                    let ref_agg = eval_aggregate_ref(&expected_rows, &agg, &schema);
                    assert_eq!(actual_agg.len(), ref_agg.len());
                    for (idx, (a, r)) in actual_agg.iter().zip(&ref_agg).enumerate() {
                        assert_float_close(
                            a.value,
                            *r,
                            &format!(
                                "aggregate op #{idx} ({:?}) for filter {:?}",
                                a.op, agg.filter
                            ),
                        );
                    }
                }

                backend.close().await;
            });
            Ok(())
        })
        .unwrap();
}

// ===========================================================================
// Suite 2: Differential Cedar Read Certification Fuzzer
// ===========================================================================

#[derive(Debug, Clone, Copy)]
enum CedarTenancyMode {
    None,
    LegacyColumn,
    Child,
    Root,
}

#[derive(Debug, Clone)]
struct CedarRowSeed {
    txt: Option<usize>,
    num: Option<usize>,
    flag: Option<bool>,
    ts: Option<usize>,
    status: Option<usize>,
    tags: Option<Vec<usize>>,
    tenant: Option<usize>,
}

#[derive(Debug, Clone)]
struct CedarCase {
    tenancy: CedarTenancyMode,
    array_named_value: bool,
    row_seeds: Vec<CedarRowSeed>,
    scope_kind: u8,
    filter: Option<Filter>,
    sort: Vec<(String, SortOrder)>,
    limit: Option<usize>,
    offset: Option<usize>,
    include_total: bool,
}

fn arb_cedar_case() -> impl Strategy<Value = CedarCase> {
    let tenancy_strat = prop_oneof![
        Just(CedarTenancyMode::None),
        Just(CedarTenancyMode::LegacyColumn),
        Just(CedarTenancyMode::Child),
        Just(CedarTenancyMode::Root),
    ];
    (tenancy_strat, any::<bool>()).prop_flat_map(|(tenancy, array_named_value)| {
        let array_col = if array_named_value { "value" } else { "tags" };
        let leaf = prop_oneof![
            (arb_cmp_op(), 0..TEXT_SAMPLES.len()).prop_map(|(op, i)| {
                make_cmp(
                    op,
                    FieldPath::single("txt"),
                    DynamicValue::Text(TEXT_SAMPLES[i].into()),
                )
            }),
            (0..TEXT_SAMPLES.len())
                .prop_map(|i| Filter::starts_with(FieldPath::single("txt"), TEXT_SAMPLES[i])),
            (arb_cmp_op(), 0..INT_SAMPLES.len()).prop_map(|(op, i)| {
                make_cmp(
                    op,
                    FieldPath::single("num"),
                    DynamicValue::Integer(INT_SAMPLES[i]),
                )
            }),
            (any::<bool>(), any::<bool>()).prop_map(|(eq, b)| {
                if eq {
                    Filter::eq(FieldPath::single("flag"), DynamicValue::Boolean(b))
                } else {
                    Filter::ne(FieldPath::single("flag"), DynamicValue::Boolean(b))
                }
            }),
            (arb_cmp_op(), 0..TS_SAMPLES.len()).prop_map(|(op, i)| {
                make_cmp(
                    op,
                    FieldPath::single("ts"),
                    DynamicValue::DateTime(parse_utc(TS_SAMPLES[i])),
                )
            }),
            (0..TAG_SAMPLES.len())
                .prop_map(move |i| Filter::contains(FieldPath::single(array_col), TAG_SAMPLES[i])),
            prop::sample::select(vec!["txt", "num", "flag", "ts", "status", array_col])
                .prop_map(|c| Filter::eq(FieldPath::single(c), DynamicValue::Null)),
        ];
        let filter_strat = leaf.prop_recursive(2, 8, 2, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..=2).prop_map(Filter::and),
                prop::collection::vec(inner.clone(), 0..=2).prop_map(Filter::or),
                inner.prop_map(Filter::negate),
            ]
        });
        let row_strat = (
            arb_opt_idx(TEXT_SAMPLES.len()),
            arb_opt_idx(INT_SAMPLES.len()),
            prop_oneof![1 => Just(None), 3 => any::<bool>().prop_map(Some)],
            arb_opt_idx(TS_SAMPLES.len()),
            arb_opt_idx(ENUM_SAMPLES.len()),
            prop_oneof![
                1 => Just(None),
                3 => prop::collection::vec(0..TAG_SAMPLES.len(), 0..=2).prop_map(Some),
            ],
            arb_opt_idx(TENANT_SAMPLES.len()),
        )
            .prop_map(|(txt, num, flag, ts, status, tags, tenant)| CedarRowSeed {
                txt,
                num,
                flag,
                ts,
                status,
                tags,
                tenant,
            });
        let sort_cols = vec![
            "txt".to_string(),
            "num".to_string(),
            "ts".to_string(),
            "id".to_string(),
        ];
        (
            Just(tenancy),
            Just(array_named_value),
            prop::collection::vec(row_strat, 0..=8),
            0u8..4,
            prop_oneof![1 => Just(None), 3 => filter_strat.prop_map(Some)],
            prop::collection::vec(
                (
                    prop::sample::select(sort_cols),
                    prop_oneof![Just(SortOrder::Ascending), Just(SortOrder::Descending)],
                ),
                0..=2,
            ),
            prop_oneof![Just(None), Just(Some(0)), Just(Some(2)), Just(Some(10))],
            prop_oneof![Just(None), Just(Some(0)), Just(Some(1)), Just(Some(5))],
            any::<bool>(),
        )
            .prop_map(
                |(
                    tenancy,
                    array_named_value,
                    row_seeds,
                    scope_kind,
                    filter,
                    sort,
                    limit,
                    offset,
                    include_total,
                )| CedarCase {
                    tenancy,
                    array_named_value,
                    row_seeds,
                    scope_kind,
                    filter,
                    sort,
                    limit,
                    offset,
                    include_total,
                },
            )
    })
}

#[test]
fn differential_cedar_read_matches_reference_evaluator() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let mut runner = proptest::test_runner::TestRunner::new(proptest_cfg(64));
    runner
        .run(
            &arb_cedar_case(),
            |CedarCase {
                 tenancy,
                 array_named_value,
                 row_seeds,
                 scope_kind,
                 filter,
                 sort,
                 limit,
                 offset,
                 include_total,
             }| {
                rt.block_on(async {
                    let backend = SqliteBackend::connect_in_memory().await.unwrap();
                    let array_col = if array_named_value { "value" } else { "tags" };
                    let text = || FieldType::Text(TextConstraints::unconstrained());
                    let f = |name, ft| FieldDefinition::new(FieldName::new(name).unwrap(), ft);
                    let annotations = match tenancy {
                        CedarTenancyMode::None | CedarTenancyMode::LegacyColumn => vec![],
                        CedarTenancyMode::Child => vec![Annotation::Tenant(TenantKind::Child {
                            parent: SchemaName::new("Org").unwrap(),
                        })],
                        CedarTenancyMode::Root => vec![Annotation::Tenant(TenantKind::Root)],
                    };
                    let schema = SchemaDefinition::new(
                        SchemaId::new(),
                        SchemaName::new("CedarFuzz").unwrap(),
                        vec![
                            f("txt", text()),
                            f(
                                "num",
                                FieldType::Integer(IntegerConstraints::unconstrained()),
                            ),
                            f("flag", FieldType::Boolean),
                            f("ts", FieldType::DateTime),
                            f(
                                "status",
                                FieldType::Enum(
                                    EnumVariants::new(
                                        ENUM_SAMPLES.iter().map(|s| (*s).to_string()).collect(),
                                    )
                                    .unwrap(),
                                ),
                            ),
                            f(array_col, FieldType::Array(Box::new(text()))),
                            f("payload", FieldType::Json),
                        ],
                        annotations,
                    )
                    .unwrap();
                    install_schema(&backend, &schema).await;
                    if matches!(tenancy, CedarTenancyMode::LegacyColumn) {
                        exec_raw(
                            &backend,
                            r#"ALTER TABLE "CedarFuzz" ADD COLUMN "_tenant" TEXT"#,
                        )
                        .await;
                    }

                    let has_tenant_col = !matches!(tenancy, CedarTenancyMode::None);
                    let mut rows = Vec::with_capacity(row_seeds.len());
                    for seed in &row_seeds {
                        let mut fields = BTreeMap::new();
                        if let Some(i) = seed.txt {
                            fields.insert("txt".into(), DynamicValue::Text(TEXT_SAMPLES[i].into()));
                        }
                        if let Some(i) = seed.num {
                            fields.insert("num".into(), DynamicValue::Integer(INT_SAMPLES[i]));
                        }
                        if let Some(b) = seed.flag {
                            fields.insert("flag".into(), DynamicValue::Boolean(b));
                        }
                        if let Some(i) = seed.ts {
                            fields.insert(
                                "ts".into(),
                                DynamicValue::DateTime(parse_utc(TS_SAMPLES[i])),
                            );
                        }
                        if let Some(i) = seed.status {
                            fields.insert(
                                "status".into(),
                                DynamicValue::Enum(ENUM_SAMPLES[i].into()),
                            );
                        }
                        if let Some(idxs) = &seed.tags {
                            fields.insert(
                                array_col.into(),
                                DynamicValue::Array(
                                    idxs.iter()
                                        .map(|&i| DynamicValue::Text(TAG_SAMPLES[i].into()))
                                        .collect(),
                                ),
                            );
                        }
                        fields.insert(
                            "payload".into(),
                            DynamicValue::Json(serde_json::json!({"ok": true})),
                        );
                        let created = backend
                            .create(&Entity::new(schema.name.clone(), fields))
                            .await
                            .unwrap();
                        if has_tenant_col {
                            let tenant = seed.tenant.map(|i| TENANT_SAMPLES[i]);
                            exec_bind(
                                &backend,
                                r#"UPDATE "CedarFuzz" SET "_tenant" = ?1 WHERE "id" = ?2"#,
                                &[tenant, Some(created.id.as_str())],
                            )
                            .await;
                        }
                        rows.push(backend.get(&schema.name, &created.id).await.unwrap());
                    }

                    let scope = match scope_kind {
                        0 => CedarReadScope::Unrestricted,
                        1 => CedarReadScope::TenantMembers(vec![]),
                        2 => {
                            if matches!(tenancy, CedarTenancyMode::Root) {
                                let members = rows
                                    .first()
                                    .map(|r| vec![r.id.to_string()])
                                    .unwrap_or_default();
                                CedarReadScope::TenantMembers(members)
                            } else {
                                CedarReadScope::TenantMembers(vec!["org_a".into()])
                            }
                        }
                        _ => {
                            if matches!(tenancy, CedarTenancyMode::Root) {
                                let members =
                                    rows.iter().take(2).map(|r| r.id.to_string()).collect();
                                CedarReadScope::TenantMembers(members)
                            } else {
                                CedarReadScope::TenantMembers(vec!["org_a".into(), "org_b".into()])
                            }
                        }
                    };

                    let mut query = Query::new(schema.id.clone());
                    query.filter = filter;
                    query.sort = sort
                        .into_iter()
                        .map(|(c, o)| (FieldPath::single(c), o))
                        .collect();
                    query.limit = limit;
                    query.offset = offset;
                    query.include_total = include_total;

                    let certified = backend
                        .query_cedar_compatible(&schema, &query, &scope)
                        .await
                        .unwrap()
                        .expect("valid STRICT schema and rows must certify for Cedar read");

                    let scoped_rows: Vec<Entity> = rows
                        .into_iter()
                        .filter(|e| match (&scope, tenancy) {
                            (CedarReadScope::Unrestricted, _) | (_, CedarTenancyMode::None) => true,
                            (CedarReadScope::TenantMembers(members), CedarTenancyMode::Root) => {
                                members.iter().any(|m| m == e.id.as_str())
                            }
                            (CedarReadScope::TenantMembers(members), CedarTenancyMode::Child) => {
                                matches!(
                                    e.field("_tenant"),
                                    Some(DynamicValue::Text(t)) if members.iter().any(|m| m == t)
                                )
                            }
                            (
                                CedarReadScope::TenantMembers(members),
                                CedarTenancyMode::LegacyColumn,
                            ) => match e.field("_tenant") {
                                None | Some(DynamicValue::Null) => true,
                                Some(DynamicValue::Text(t)) => members.iter().any(|m| m == t),
                                _ => false,
                            },
                        })
                        .collect();

                    let (ref_entities, ref_total) = eval_query_ref(&scoped_rows, &query, &schema);
                    assert_eq!(certified.total_count, ref_total);
                    if !query.deterministic_sort().is_empty() {
                        assert_eq!(
                            certified.entities.iter().map(|e| &e.id).collect::<Vec<_>>(),
                            ref_entities.iter().map(|e| &e.id).collect::<Vec<_>>()
                        );
                    } else {
                        assert_eq!(
                            certified
                                .entities
                                .iter()
                                .map(|e| &e.id)
                                .collect::<BTreeSet<_>>(),
                            ref_entities.iter().map(|e| &e.id).collect::<BTreeSet<_>>()
                        );
                    }

                    backend.close().await;
                });
                Ok(())
            },
        )
        .unwrap();
}

// ===========================================================================
// Suite 3: Random Multi-Step Migration Sequence Fuzzer
// ===========================================================================

#[derive(Debug, Clone, Copy)]
enum InitFieldKind {
    TextUnconstrained,
    TextMax16,
    Integer,
    Float,
    Boolean,
    DateTime,
    Enum3,
    Bytes,
    ArrayText,
    RelOne,
}

#[derive(Debug, Clone)]
enum MigrationOp {
    AddField {
        kind: InitFieldKind,
        required: bool,
        with_default: bool,
        indexed: bool,
        unique: bool,
        use_i64_min_default: bool,
    },
    RemoveField {
        slot: usize,
    },
    RemoveAndReaddSameName {
        slot: usize,
        new_kind: InitFieldKind,
    },
    RenameField {
        slot: usize,
        also_index: bool,
        also_set_default: bool,
    },
    ToggleIndex {
        slot: usize,
    },
    ToggleUnique {
        slot: usize,
    },
    ToggleDefault {
        slot: usize,
        use_i64_min: bool,
    },
    ToggleRequired {
        slot: usize,
    },
    ChangeType {
        slot: usize,
        mode: u8,
    },
    ToggleRelation {
        add_or_remove: bool,
    },
}

fn arb_init_kind() -> impl Strategy<Value = InitFieldKind> {
    prop_oneof![
        Just(InitFieldKind::TextUnconstrained),
        Just(InitFieldKind::TextMax16),
        Just(InitFieldKind::Integer),
        Just(InitFieldKind::Float),
        Just(InitFieldKind::Boolean),
        Just(InitFieldKind::DateTime),
        Just(InitFieldKind::Enum3),
        Just(InitFieldKind::Bytes),
        Just(InitFieldKind::ArrayText),
        Just(InitFieldKind::RelOne),
    ]
}

fn arb_migration_op() -> impl Strategy<Value = MigrationOp> {
    prop_oneof![
        3 => (
            arb_init_kind(),
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
        )
            .prop_map(
                |(kind, required, with_default, indexed, unique, use_i64_min_default)| {
                    MigrationOp::AddField {
                        kind,
                        required,
                        with_default,
                        indexed,
                        unique,
                        use_i64_min_default,
                    }
                },
            ),
        2 => (0usize..8).prop_map(|slot| MigrationOp::RemoveField { slot }),
        2 => (0usize..8, arb_init_kind()).prop_map(|(slot, new_kind)| {
            MigrationOp::RemoveAndReaddSameName { slot, new_kind }
        }),
        3 => (0usize..8, any::<bool>(), any::<bool>()).prop_map(
            |(slot, also_index, also_set_default)| MigrationOp::RenameField {
                slot,
                also_index,
                also_set_default,
            },
        ),
        2 => (0usize..8).prop_map(|slot| MigrationOp::ToggleIndex { slot }),
        2 => (0usize..8).prop_map(|slot| MigrationOp::ToggleUnique { slot }),
        2 => (0usize..8, any::<bool>()).prop_map(|(slot, use_i64_min)| MigrationOp::ToggleDefault {
            slot,
            use_i64_min,
        }),
        2 => (0usize..8).prop_map(|slot| MigrationOp::ToggleRequired { slot }),
        4 => (0usize..8, 0u8..6).prop_map(|(slot, mode)| MigrationOp::ChangeType { slot, mode }),
        2 => any::<bool>().prop_map(|add_or_remove| MigrationOp::ToggleRelation { add_or_remove }),
    ]
}

fn field_type_for(kind: InitFieldKind) -> FieldType {
    match kind {
        InitFieldKind::TextUnconstrained => FieldType::Text(TextConstraints::unconstrained()),
        InitFieldKind::TextMax16 => FieldType::Text(TextConstraints::with_max_length(16)),
        InitFieldKind::Integer => FieldType::Integer(IntegerConstraints::unconstrained()),
        InitFieldKind::Float => FieldType::Float(FloatConstraints::unconstrained()),
        InitFieldKind::Boolean => FieldType::Boolean,
        InitFieldKind::DateTime => FieldType::DateTime,
        InitFieldKind::Enum3 => FieldType::Enum(
            EnumVariants::new(vec!["draft".into(), "open".into(), "closed".into()]).unwrap(),
        ),
        InitFieldKind::Bytes => FieldType::Bytes(BytesConstraints::with_max_size(16)),
        InitFieldKind::ArrayText => {
            FieldType::Array(Box::new(FieldType::Text(TextConstraints::unconstrained())))
        }
        InitFieldKind::RelOne => FieldType::Relation {
            target: SchemaName::new("RefTarget").unwrap(),
            cardinality: Cardinality::One,
        },
    }
}

fn compatible_default(ft: &FieldType, use_i64_min: bool) -> Option<(DefaultValue, DynamicValue)> {
    match ft {
        FieldType::Text(_) | FieldType::RichText => Some((
            DefaultValue::String("it's_ok".into()),
            DynamicValue::Text("it's_ok".into()),
        )),
        FieldType::Integer(_) => {
            let v = if use_i64_min { i64::MIN } else { 7 };
            Some((DefaultValue::Integer(v), DynamicValue::Integer(v)))
        }
        FieldType::Float(_) => Some((DefaultValue::Float("1.5".into()), DynamicValue::Float(1.5))),
        FieldType::Boolean => Some((DefaultValue::Boolean(true), DynamicValue::Boolean(true))),
        FieldType::DateTime => Some((
            DefaultValue::String("2026-06-01T12:00:00+02:00".into()),
            DynamicValue::DateTime(parse_utc("2026-06-01T10:00:00Z")),
        )),
        FieldType::Enum(variants) => {
            let first = variants.as_slice().first()?.clone();
            Some((
                DefaultValue::String(first.clone()),
                DynamicValue::Enum(first),
            ))
        }
        _ => None,
    }
}

fn seed_value_for(ft: &FieldType, row_idx: usize, ref_ids: &[EntityId]) -> DynamicValue {
    match ft {
        FieldType::Text(c) => {
            let candidates = ["hello", "café", "it's", "row_3", "row_4"];
            let s = candidates[row_idx % candidates.len()];
            let trimmed: String = match c.max_length {
                Some(max) => s.chars().take(max as usize).collect(),
                None => s.to_string(),
            };
            DynamicValue::Text(format!("{trimmed}_{row_idx}"))
        }
        FieldType::Integer(_) => {
            let vals = [i64::MIN, -42, 0, 123, i64::MAX];
            DynamicValue::Integer(vals[row_idx % vals.len()])
        }
        FieldType::Float(_) => {
            let vals = [-12.5, -0.25, 0.0, 3.75, 99.5];
            DynamicValue::Float(vals[row_idx % vals.len()])
        }
        FieldType::Boolean => DynamicValue::Boolean(row_idx.is_multiple_of(2)),
        FieldType::DateTime => {
            let ts = [
                "2026-01-01T00:00:00Z",
                "2026-01-01T00:00:00.000000001Z",
                "2026-06-01T12:00:00.5+02:00",
                "2026-12-31T23:59:59.999999999Z",
                "1999-05-05T05:05:05Z",
            ];
            DynamicValue::DateTime(parse_utc(ts[row_idx % ts.len()]))
        }
        FieldType::Enum(variants) => {
            let slice = variants.as_slice();
            DynamicValue::Enum(slice[row_idx % slice.len()].clone())
        }
        FieldType::Bytes(_) => {
            let blobs: &[&[u8]] = &[&[0xFF, 0x00, 0xFE], &[1, 2, 3], &[], &[0xAB], &[0x10, 0x20]];
            DynamicValue::Bytes(blobs[row_idx % blobs.len()].to_vec())
        }
        FieldType::Array(_) => DynamicValue::Array(vec![
            DynamicValue::Text(format!("t{row_idx}")),
            DynamicValue::Text("shared".into()),
        ]),
        FieldType::Relation {
            cardinality: Cardinality::One,
            ..
        } => DynamicValue::Ref(ref_ids[row_idx % ref_ids.len()].clone()),
        _ => DynamicValue::Null,
    }
}

fn hex_pg_bytes(bytes: &[u8]) -> String {
    let mut out = String::from("\\x");
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn sqlite_format_real(f: f64) -> String {
    if f == 0.0 {
        return "0.0".into();
    }
    let abs = f.abs();
    if !(1e-4..1e15).contains(&abs) {
        let sci = format!("{f:.14e}");
        let (mantissa, exp_str) = sci.split_once('e').unwrap();
        let trimmed = mantissa.trim_end_matches('0');
        let mantissa = if trimmed.ends_with('.') {
            format!("{trimmed}0")
        } else {
            trimmed.to_owned()
        };
        let exp: i32 = exp_str.parse().unwrap();
        format!("{mantissa}e{exp:+03}")
    } else if f.fract() == 0.0 {
        format!("{f:.1}")
    } else {
        f.to_string()
    }
}

fn sqlite_cast_to_text(val: &DynamicValue, old_type: &FieldType) -> DynamicValue {
    match (val, old_type) {
        (DynamicValue::Null, _) => DynamicValue::Null,
        (DynamicValue::Boolean(b), FieldType::Boolean) => {
            DynamicValue::Text(if *b { "true" } else { "false" }.into())
        }
        (DynamicValue::Bytes(b), FieldType::Bytes(_)) => DynamicValue::Text(hex_pg_bytes(b)),
        (DynamicValue::DateTime(dt), FieldType::DateTime) => {
            DynamicValue::Text(schema_forge_sqlite::value::format_datetime(dt))
        }
        (DynamicValue::Integer(i), _) => DynamicValue::Text(i.to_string()),
        (DynamicValue::Float(f), _) => DynamicValue::Text(sqlite_format_real(*f)),
        (DynamicValue::Enum(s) | DynamicValue::Text(s), _) => DynamicValue::Text(s.clone()),
        (DynamicValue::Array(_), _) => DynamicValue::Text(
            schema_forge_sqlite::value::canonical_json_string(
                &schema_forge_sqlite::value::dynamic_to_json(val).unwrap(),
            )
            .unwrap(),
        ),
        _ => DynamicValue::Null,
    }
}

fn has_duplicates_for_unique(
    rows: &BTreeMap<EntityId, BTreeMap<String, DynamicValue>>,
    col: &str,
    per_tenant: bool,
) -> bool {
    let mut seen = BTreeSet::new();
    for fields in rows.values() {
        let val = fields.get(col).unwrap_or(&DynamicValue::Null);
        if matches!(val, DynamicValue::Null) {
            continue;
        }
        let tenant_key = if per_tenant {
            match fields.get("_tenant") {
                Some(DynamicValue::Text(t)) => Some(t.clone()),
                _ => None,
            }
        } else {
            Some(String::new())
        };
        if per_tenant && tenant_key.is_none() {
            continue;
        }
        let encoded = format!("{tenant_key:?}|{val:?}");
        if !seen.insert(encoded) {
            return true;
        }
    }
    false
}

fn violates_sqlite_check(field_type: &FieldType, value: &DynamicValue) -> bool {
    match (field_type, value) {
        (_, DynamicValue::Null) => false,
        (FieldType::Text(c), DynamicValue::Text(s)) => c
            .max_length
            .is_some_and(|max| s.contains('\0') || s.chars().count() > max as usize),
        (FieldType::Integer(c), DynamicValue::Integer(i)) => {
            c.min.is_some_and(|min| *i < min) || c.max.is_some_and(|max| *i > max)
        }
        (FieldType::Bytes(c), DynamicValue::Bytes(b)) => {
            c.max_size.is_some_and(|max| b.len() > max)
        }
        (FieldType::Enum(variants), DynamicValue::Enum(s) | DynamicValue::Text(s)) => {
            !variants.iter().any(|v| v == s)
        }
        _ => false,
    }
}

fn simulate_migration_steps(
    ref_rows: &BTreeMap<EntityId, BTreeMap<String, DynamicValue>>,
    steps: &[MigrationStep],
    next_schema: &SchemaDefinition,
    tenanted: bool,
) -> (BTreeMap<EntityId, BTreeMap<String, DynamicValue>>, bool) {
    let mut rows = ref_rows.clone();
    let mut orig_was_null: BTreeMap<EntityId, BTreeMap<String, bool>> = rows
        .iter()
        .map(|(id, fields)| {
            let nulls = fields
                .iter()
                .map(|(k, v)| (k.clone(), matches!(v, DynamicValue::Null)))
                .collect();
            (id.clone(), nulls)
        })
        .collect();
    let mut expected_failure = false;

    for step in steps {
        match step {
            MigrationStep::AddField { field } => {
                let val = DiffEngine::backfill_value(field).unwrap_or(DynamicValue::Null);
                for (id, row) in &mut rows {
                    row.insert(field.name.to_string(), val.clone());
                    orig_was_null
                        .get_mut(id)
                        .unwrap()
                        .insert(field.name.to_string(), true);
                }
            }
            MigrationStep::AddRelation { name, .. } => {
                for (id, row) in &mut rows {
                    row.insert(name.to_string(), DynamicValue::Null);
                    orig_was_null
                        .get_mut(id)
                        .unwrap()
                        .insert(name.to_string(), true);
                }
            }
            MigrationStep::RemoveField { name } | MigrationStep::RemoveRelation { name } => {
                for (id, row) in &mut rows {
                    row.remove(name.as_str());
                    orig_was_null.get_mut(id).unwrap().remove(name.as_str());
                }
            }
            MigrationStep::RenameField { old_name, new_name } => {
                for (id, row) in &mut rows {
                    if let Some(v) = row.remove(old_name.as_str()) {
                        row.insert(new_name.to_string(), v);
                    }
                    if let Some(was_null) =
                        orig_was_null.get_mut(id).unwrap().remove(old_name.as_str())
                    {
                        orig_was_null
                            .get_mut(id)
                            .unwrap()
                            .insert(new_name.to_string(), was_null);
                    }
                }
            }
            MigrationStep::ChangeType {
                name,
                old_type,
                transform,
                ..
            } => {
                let col = name.as_str();
                for row in rows.values_mut() {
                    let cur = row.get(col).cloned().unwrap_or(DynamicValue::Null);
                    let next = match transform {
                        ValueTransform::Identity => cur,
                        ValueTransform::IntegerToFloat => match cur {
                            DynamicValue::Integer(i) => DynamicValue::Float(i as f64),
                            other => other,
                        },
                        ValueTransform::FloatToInteger => match cur {
                            DynamicValue::Float(f) => DynamicValue::Integer(f as i64),
                            other => other,
                        },
                        ValueTransform::ToString => sqlite_cast_to_text(&cur, old_type),
                        ValueTransform::NullRemovedEnumVariants { variants } => match cur {
                            DynamicValue::Enum(ref s) if variants.iter().any(|v| v == s) => {
                                DynamicValue::Null
                            }
                            other => other,
                        },
                        ValueTransform::SetNull => DynamicValue::Null,
                        _ => cur,
                    };
                    row.insert(col.to_string(), next);
                }
            }
            MigrationStep::BackfillRequired {
                field,
                default_value,
            } => {
                let col = field.as_str();
                for (id, row) in &mut rows {
                    let was_originally_null = orig_was_null
                        .get(id)
                        .and_then(|m| m.get(col))
                        .copied()
                        .unwrap_or(true);
                    if was_originally_null {
                        row.insert(col.to_string(), default_value.clone());
                    }
                }
            }
            _ => {}
        }
    }

    for fd in &next_schema.fields {
        let col = fd.name.as_str();
        if fd.is_required()
            && rows
                .values()
                .any(|r| matches!(r.get(col), None | Some(DynamicValue::Null)))
        {
            expected_failure = true;
        }
        if fd.is_unique() && has_duplicates_for_unique(&rows, col, tenanted) {
            expected_failure = true;
        }
        if rows.values().any(|r| {
            r.get(col)
                .is_some_and(|v| violates_sqlite_check(&fd.field_type, v))
        }) {
            expected_failure = true;
        }
    }

    (rows, expected_failure)
}

async fn assert_sqlite_integrity(backend: &SqliteBackend, label: &str) {
    let mut rtx = backend.engine().begin_read().await.unwrap();
    let integrity: String = sqlx::query_scalar("PRAGMA integrity_check;")
        .fetch_one(&mut *rtx)
        .await
        .unwrap();
    assert_eq!(
        integrity, "ok",
        "PRAGMA integrity_check failed after {label}"
    );
    let fk_rows = sqlx::query("PRAGMA foreign_key_check;")
        .fetch_all(&mut *rtx)
        .await
        .unwrap();
    assert!(
        fk_rows.is_empty(),
        "PRAGMA foreign_key_check non-empty ({} rows) after {label}",
        fk_rows.len()
    );
    rtx.commit().await.unwrap();
}

async fn snapshot_all_rows(
    backend: &SqliteBackend,
    schema: &SchemaDefinition,
) -> BTreeMap<EntityId, BTreeMap<String, DynamicValue>> {
    let res = backend
        .query(
            &Query::new(schema.id.clone()).with_sort(FieldPath::single("id"), SortOrder::Ascending),
        )
        .await
        .unwrap();
    res.entities.into_iter().map(|e| (e.id, e.fields)).collect()
}

#[test]
fn random_multi_step_migration_sequences_preserve_integrity_and_semantics() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let strategy = (
        any::<bool>(), // use_wal_file
        any::<bool>(), // initial tenanted
        any::<bool>(), // enable_tenancy_mid_chain (when initially false)
        prop::collection::vec(arb_init_kind(), 2..=4),
        2usize..=5, // row_count
        prop::collection::vec(prop::collection::vec(arb_migration_op(), 1..=2), 3..=6),
    );

    let mut runner = proptest::test_runner::TestRunner::new(proptest_cfg(48));
    runner
        .run(
            &strategy,
            |(
                use_wal_file,
                initial_tenanted,
                enable_tenancy_mid_chain,
                init_kinds,
                row_count,
                step_batches,
            )| {
                rt.block_on(async {
                    let (_dir_guard, backend) = if use_wal_file {
                        let (dir, b) = wal_backend("proptest_mig.db").await;
                        (Some(dir), b)
                    } else {
                        (None, SqliteBackend::connect_in_memory().await.unwrap())
                    };

                    // Companion RefTarget table with 2 live entities for FK enforcement.
                    let target_schema = SchemaDefinition::new(
                        SchemaId::new(),
                        SchemaName::new("RefTarget").unwrap(),
                        vec![FieldDefinition::new(
                            FieldName::new("title").unwrap(),
                            FieldType::Text(TextConstraints::unconstrained()),
                        )],
                        vec![],
                    )
                    .unwrap();
                    install_schema(&backend, &target_schema).await;
                    let mut ref_ids = Vec::new();
                    for idx in 0..2 {
                        let e = backend
                            .create(&Entity::new(
                                target_schema.name.clone(),
                                BTreeMap::from([(
                                    "title".into(),
                                    DynamicValue::Text(format!("target_{idx}")),
                                )]),
                            ))
                            .await
                            .unwrap();
                        ref_ids.push(e.id);
                    }

                    let mut next_col_id = 0usize;
                    let mut alloc_name = |prefix: &str| {
                        next_col_id += 1;
                        FieldName::new(format!("{prefix}_{next_col_id}")).unwrap()
                    };
                    let mut current_fields: Vec<FieldDefinition> = init_kinds
                        .iter()
                        .map(|&k| FieldDefinition::new(alloc_name("f"), field_type_for(k)))
                        .collect();
                    let tenanted = initial_tenanted;
                    let annotations = if tenanted {
                        vec![Annotation::Tenant(TenantKind::Child {
                            parent: SchemaName::new("Org").unwrap(),
                        })]
                    } else {
                        vec![]
                    };
                    let schema_id = SchemaId::new();
                    let schema_name = SchemaName::new("MigTarget").unwrap();
                    let mut current_schema = SchemaDefinition::new(
                        schema_id.clone(),
                        schema_name.clone(),
                        current_fields.clone(),
                        annotations.clone(),
                    )
                    .unwrap();
                    backend
                        .apply_schema_change(
                            &current_schema.name,
                            &DiffEngine::create_new(&current_schema).steps,
                            Some(&current_schema),
                        )
                        .await
                        .unwrap();
                    backend.finalize_schema_migrations().await.unwrap();

                    let mut ref_rows: BTreeMap<EntityId, BTreeMap<String, DynamicValue>> =
                        BTreeMap::new();
                    for r in 0..row_count {
                        let mut fields = BTreeMap::new();
                        for (c_idx, fd) in current_schema.fields.iter().enumerate() {
                            let val = if r == 0 && c_idx.is_multiple_of(2) {
                                DynamicValue::Null
                            } else {
                                seed_value_for(&fd.field_type, r, &ref_ids)
                            };
                            if !matches!(val, DynamicValue::Null) {
                                fields.insert(fd.name.to_string(), val);
                            }
                        }
                        let created = backend
                            .create(&Entity::new(schema_name.clone(), fields))
                            .await
                            .unwrap();
                        if tenanted {
                            let t = if r == 0 {
                                Some("org_a")
                            } else {
                                Some(TENANT_SAMPLES[r % TENANT_SAMPLES.len()])
                            };
                            exec_bind(
                                &backend,
                                r#"UPDATE "MigTarget" SET "_tenant" = ?1 WHERE "id" = ?2"#,
                                &[t, Some(created.id.as_str())],
                            )
                            .await;
                        }
                        let stored = backend.get(&schema_name, &created.id).await.unwrap();
                        ref_rows.insert(stored.id, stored.fields);
                    }
                    assert_sqlite_integrity(&backend, "initial seed").await;

                    for (step_idx, batch) in step_batches.iter().enumerate() {
                        // Exercise tenancy transition guard + legacy `_tenant` preservation on step 1:
                        // 1) Both `apply_schema_change` and `store_schema_metadata` must refuse
                        //    automatic `@tenant` toggling cleanly without mutating live rows.
                        // 2) Adding a legacy `_tenant` column physically must survive all subsequent
                        //    12-step shadow rebuilds (`spec.tenanted |= has_tenant`).
                        if step_idx == 1 && !tenanted && enable_tenancy_mid_chain {
                            let mut toggled_annotations = annotations.clone();
                            toggled_annotations.push(Annotation::Tenant(TenantKind::Child {
                                parent: SchemaName::new("Org").unwrap(),
                            }));
                            let tenanted_schema = SchemaDefinition::new(
                                schema_id.clone(),
                                schema_name.clone(),
                                current_fields.clone(),
                                toggled_annotations,
                            )
                            .unwrap();
                            let tenant_plan = DiffEngine::diff(&current_schema, &tenanted_schema);
                            assert!(
                                backend
                                    .apply_schema_change(
                                        &schema_name,
                                        &tenant_plan.steps,
                                        Some(&tenanted_schema),
                                    )
                                    .await
                                    .is_err(),
                                "apply_schema_change must refuse automatic @tenant toggle"
                            );
                            assert!(
                                backend
                                    .store_schema_metadata(&tenanted_schema)
                                    .await
                                    .is_err(),
                                "store_schema_metadata must refuse automatic @tenant toggle"
                            );
                            exec_raw(
                                &backend,
                                r#"ALTER TABLE "MigTarget" ADD COLUMN "_tenant" TEXT"#,
                            )
                            .await;
                            for (r, (id, row)) in ref_rows.iter_mut().enumerate() {
                                let t = TENANT_SAMPLES[r % TENANT_SAMPLES.len()];
                                exec_bind(
                                    &backend,
                                    r#"UPDATE "MigTarget" SET "_tenant" = ?1 WHERE "id" = ?2"#,
                                    &[Some(t), Some(id.as_str())],
                                )
                                .await;
                                row.insert("_tenant".into(), DynamicValue::Text(t.into()));
                            }
                            assert_sqlite_integrity(&backend, "legacy _tenant column addition")
                                .await;
                        }

                        let mut next_fields: Vec<FieldDefinition> = current_fields
                            .iter()
                            .cloned()
                            .map(|mut f| {
                                f.annotations
                                    .retain(|a| !matches!(a, FieldAnnotation::RenamedFrom { .. }));
                                f
                            })
                            .collect();

                        for op in batch {
                            match *op {
                                MigrationOp::AddField {
                                    kind,
                                    required,
                                    with_default,
                                    indexed,
                                    unique,
                                    use_i64_min_default,
                                } => {
                                    let ft = field_type_for(kind);
                                    let name = alloc_name("add");
                                    let mut mods = Vec::new();
                                    if with_default || required {
                                        if let Some((def_val, _)) =
                                            compatible_default(&ft, use_i64_min_default)
                                        {
                                            if required {
                                                mods.push(FieldModifier::Required);
                                            }
                                            mods.push(FieldModifier::Default { value: def_val });
                                        }
                                    }
                                    if indexed && !matches!(ft, FieldType::Relation { .. }) {
                                        mods.push(FieldModifier::Indexed);
                                    }
                                    if unique && !matches!(ft, FieldType::Relation { .. }) {
                                        mods.push(FieldModifier::Unique);
                                    }
                                    next_fields
                                        .push(FieldDefinition::with_modifiers(name, ft, mods));
                                }
                                MigrationOp::RemoveField { slot } => {
                                    if next_fields.len() > 1 {
                                        let idx = slot % next_fields.len();
                                        next_fields.remove(idx);
                                    }
                                }
                                MigrationOp::RemoveAndReaddSameName { slot, new_kind } => {
                                    let idx = slot % next_fields.len();
                                    let col_name = next_fields[idx].name.clone();
                                    let new_ft = field_type_for(new_kind);
                                    if current_schema.field(col_name.as_str()).is_some()
                                        && next_fields[idx].field_type != new_ft
                                        && !matches!(
                                            (&next_fields[idx].field_type, &new_ft),
                                            (FieldType::Relation { .. }, _)
                                                | (_, FieldType::Relation { .. })
                                        )
                                    {
                                        // Changing to an incompatible type triggers SetNull / ToString
                                        // via DiffEngine without losing column identity.
                                        next_fields[idx].modifiers.retain(|m| {
                                            !matches!(m, FieldModifier::Default { .. })
                                        });
                                        next_fields[idx].field_type = new_ft;
                                    }
                                }
                                MigrationOp::RenameField {
                                    slot,
                                    also_index,
                                    also_set_default,
                                } => {
                                    let idx = slot % next_fields.len();
                                    let old_name = next_fields[idx].name.clone();
                                    if current_schema.field(old_name.as_str()).is_some()
                                        && next_fields[idx].annotations.is_empty()
                                    {
                                        let new_name = alloc_name("ren");
                                        next_fields[idx].name = new_name;
                                        next_fields[idx]
                                            .annotations
                                            .push(FieldAnnotation::RenamedFrom { name: old_name });
                                        if also_index
                                            && !next_fields[idx].is_indexed()
                                            && !matches!(
                                                next_fields[idx].field_type,
                                                FieldType::Relation { .. }
                                            )
                                        {
                                            next_fields[idx].modifiers.push(FieldModifier::Indexed);
                                        }
                                        if also_set_default {
                                            if let Some((def_val, _)) = compatible_default(
                                                &next_fields[idx].field_type,
                                                false,
                                            ) {
                                                next_fields[idx].modifiers.retain(|m| {
                                                    !matches!(m, FieldModifier::Default { .. })
                                                });
                                                next_fields[idx].modifiers.push(
                                                    FieldModifier::Default { value: def_val },
                                                );
                                            }
                                        }
                                    }
                                }
                                MigrationOp::ToggleIndex { slot } => {
                                    let idx = slot % next_fields.len();
                                    if !matches!(
                                        next_fields[idx].field_type,
                                        FieldType::Relation { .. }
                                    ) {
                                        if next_fields[idx].is_indexed() {
                                            next_fields[idx]
                                                .modifiers
                                                .retain(|m| !matches!(m, FieldModifier::Indexed));
                                        } else {
                                            next_fields[idx].modifiers.push(FieldModifier::Indexed);
                                        }
                                    }
                                }
                                MigrationOp::ToggleUnique { slot } => {
                                    let idx = slot % next_fields.len();
                                    if !matches!(
                                        next_fields[idx].field_type,
                                        FieldType::Relation { .. }
                                    ) {
                                        if next_fields[idx].is_unique() {
                                            next_fields[idx]
                                                .modifiers
                                                .retain(|m| !matches!(m, FieldModifier::Unique));
                                        } else {
                                            next_fields[idx].modifiers.push(FieldModifier::Unique);
                                        }
                                    }
                                }
                                MigrationOp::ToggleDefault { slot, use_i64_min } => {
                                    let idx = slot % next_fields.len();
                                    let has_default = next_fields[idx]
                                        .modifiers
                                        .iter()
                                        .any(|m| matches!(m, FieldModifier::Default { .. }));
                                    if has_default {
                                        next_fields[idx].modifiers.retain(|m| {
                                            !matches!(m, FieldModifier::Default { .. })
                                        });
                                    } else if let Some((def_val, _)) = compatible_default(
                                        &next_fields[idx].field_type,
                                        use_i64_min,
                                    ) {
                                        next_fields[idx]
                                            .modifiers
                                            .push(FieldModifier::Default { value: def_val });
                                    }
                                }
                                MigrationOp::ToggleRequired { slot } => {
                                    let idx = slot % next_fields.len();
                                    if next_fields[idx].is_required() {
                                        next_fields[idx]
                                            .modifiers
                                            .retain(|m| !matches!(m, FieldModifier::Required));
                                    } else if let Some((def_val, _)) =
                                        compatible_default(&next_fields[idx].field_type, false)
                                    {
                                        next_fields[idx].modifiers.push(FieldModifier::Required);
                                        next_fields[idx].modifiers.retain(|m| {
                                            !matches!(m, FieldModifier::Default { .. })
                                        });
                                        next_fields[idx]
                                            .modifiers
                                            .push(FieldModifier::Default { value: def_val });
                                    }
                                }
                                MigrationOp::ChangeType { slot, mode } => {
                                    let idx = slot % next_fields.len();
                                    let col_name = next_fields[idx].name.to_string();
                                    let existed_before = current_schema.field(&col_name).is_some()
                                        || next_fields[idx].annotations.iter().any(|a| {
                                            matches!(a, FieldAnnotation::RenamedFrom { .. })
                                        });
                                    if !existed_before {
                                        continue;
                                    }
                                    let old_ft = next_fields[idx].field_type.clone();
                                    let new_ft = match (&old_ft, mode % 3) {
                                        (FieldType::Integer(_), 0) => {
                                            FieldType::Float(FloatConstraints::unconstrained())
                                        }
                                        (FieldType::Integer(_), _) => {
                                            FieldType::Text(TextConstraints::unconstrained())
                                        }
                                        (FieldType::Float(_), 0) => {
                                            FieldType::Integer(IntegerConstraints::unconstrained())
                                        }
                                        (FieldType::Float(_), _) => {
                                            FieldType::Text(TextConstraints::unconstrained())
                                        }
                                        (FieldType::Boolean, _)
                                        | (FieldType::Bytes(_), _)
                                        | (FieldType::DateTime, _) => {
                                            FieldType::Text(TextConstraints::unconstrained())
                                        }
                                        (FieldType::Text(c), _) if c.max_length == Some(16) => {
                                            FieldType::Text(TextConstraints::with_max_length(64))
                                        }
                                        (FieldType::Enum(variants), 0) => {
                                            let mut vs = variants.as_slice().to_vec();
                                            let fresh = format!("v_{step_idx}");
                                            if !vs.contains(&fresh) {
                                                vs.push(fresh);
                                            }
                                            FieldType::Enum(EnumVariants::new(vs).unwrap())
                                        }
                                        (FieldType::Enum(variants), 1) if variants.len() > 1 => {
                                            let vs = variants.as_slice()[1..].to_vec();
                                            FieldType::Enum(EnumVariants::new(vs).unwrap())
                                        }
                                        (FieldType::Enum(_), _) => {
                                            FieldType::Text(TextConstraints::unconstrained())
                                        }
                                        _ => continue,
                                    };
                                    if new_ft == old_ft {
                                        continue;
                                    }
                                    next_fields[idx]
                                        .modifiers
                                        .retain(|m| !matches!(m, FieldModifier::Default { .. }));
                                    next_fields[idx].field_type = new_ft;
                                }
                                MigrationOp::ToggleRelation { add_or_remove } => {
                                    let existing_rel = next_fields.iter().position(|f| {
                                        matches!(f.field_type, FieldType::Relation { .. })
                                    });
                                    if add_or_remove || existing_rel.is_none() {
                                        next_fields.push(FieldDefinition::new(
                                            alloc_name("rel"),
                                            field_type_for(InitFieldKind::RelOne),
                                        ));
                                    } else if let Some(idx) = existing_rel {
                                        if next_fields.len() > 1 {
                                            next_fields.remove(idx);
                                        }
                                    }
                                }
                            }
                        }

                        let Ok(next_schema) = SchemaDefinition::new(
                            schema_id.clone(),
                            schema_name.clone(),
                            next_fields.clone(),
                            annotations.clone(),
                        ) else {
                            continue;
                        };
                        let plan = DiffEngine::diff(&current_schema, &next_schema);
                        if plan.steps.is_empty() {
                            continue;
                        }
                        let (expected_rows, mut expected_failure) = simulate_migration_steps(
                            &ref_rows,
                            &plan.steps,
                            &next_schema,
                            tenanted,
                        );
                        if DiffEngine::validate_transition(&current_schema, &next_schema).is_err() {
                            expected_failure = true;
                        }

                        let outcome = backend
                            .apply_schema_change(&schema_name, &plan.steps, Some(&next_schema))
                            .await;

                        if expected_failure {
                            assert!(
                                outcome.is_err(),
                                "step #{step_idx} should have rolled back atomically: {:?}",
                                plan.steps
                            );
                            assert_sqlite_integrity(
                                &backend,
                                &format!("rollback step #{step_idx}"),
                            )
                            .await;
                            let live = snapshot_all_rows(&backend, &current_schema).await;
                            assert_eq!(
                                live, ref_rows,
                                "failed step #{step_idx} mutated live rows!"
                            );
                        } else {
                            outcome.unwrap_or_else(|e| {
                                panic!(
                                    "step #{step_idx} unexpectedly failed: {e:?}\nsteps: {:?}",
                                    plan.steps
                                )
                            });
                            backend.finalize_schema_migrations().await.unwrap();
                            assert_sqlite_integrity(&backend, &format!("step #{step_idx}")).await;

                            let live = snapshot_all_rows(&backend, &next_schema).await;
                            assert_eq!(
                                live, expected_rows,
                                "row semantics mismatch after step #{step_idx}, steps={:?}",
                                plan.steps
                            );
                            current_fields = next_fields;
                            current_schema = next_schema;
                            ref_rows = expected_rows;
                        }
                    }

                    // Post-evolution CRUD smoke check against the final evolved schema.
                    let mut fresh_fields = BTreeMap::new();
                    for fd in &current_schema.fields {
                        let val = seed_value_for(&fd.field_type, row_count + 7, &ref_ids);
                        if !matches!(val, DynamicValue::Null) {
                            fresh_fields.insert(fd.name.to_string(), val);
                        }
                    }
                    let unique_would_collide = current_schema.fields.iter().any(|fd| {
                        fd.is_unique()
                            && fresh_fields.get(fd.name.as_str()).is_some_and(|v| {
                                let mut probe = ref_rows.clone();
                                probe.insert(EntityId::new("probe"), fresh_fields.clone());
                                !matches!(v, DynamicValue::Null)
                                    && has_duplicates_for_unique(&probe, fd.name.as_str(), tenanted)
                            })
                    });
                    if !unique_would_collide {
                        let created = backend
                            .create(&Entity::new(schema_name.clone(), fresh_fields.clone()))
                            .await
                            .unwrap();
                        let loaded = backend.get(&schema_name, &created.id).await.unwrap();
                        for (k, v) in &fresh_fields {
                            assert_eq!(loaded.field(k), Some(v));
                        }
                        assert_eq!(
                            backend.count(&Query::new(schema_id.clone())).await.unwrap(),
                            ref_rows.len() + 1
                        );
                        backend.delete(&schema_name, &created.id).await.unwrap();
                        assert_eq!(
                            backend.count(&Query::new(schema_id.clone())).await.unwrap(),
                            ref_rows.len()
                        );
                    }
                    assert_sqlite_integrity(&backend, "post-migration CRUD").await;
                    backend.close().await;
                });
                Ok(())
            },
        )
        .unwrap();
}
