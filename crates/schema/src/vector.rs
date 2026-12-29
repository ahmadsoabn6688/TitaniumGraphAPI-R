//! TiDB has no GIS/spatial types, but it does have native VECTOR columns and
//! distance functions, the basis for similarity / nearest-neighbor search
//! (embeddings, recommendations, "closest to" queries). Each readable VECTOR
//! column is exposed as a nearest-neighbor query:
//!
//! ```text
//! <t>_nearest_by_<col>(to: Vector!, metric: vector_metric = COSINE,
//!                      first: Int, where: <t>_bool_exp): [<t>_neighbor!]!
//! <t>_neighbor { node: <t>!  distance: Float! }
//! ```
//!
//! It runs `... ORDER BY VEC_<metric>_DISTANCE(<col>, :to) ASC LIMIT first`,
//! which is top-K search (a distinct access pattern from cursor pagination).

use std::sync::Arc;

use gqlgate_catalog::Column;
use gqlgate_config::quote;
use gqlgate_graphql::gofmt::parse_float;
use gqlgate_graphql::{
    Cost, EnumDef, EnumValueDef, ExecContext, FieldDef, FieldError, InputValueDef, Map, ObjectDef, Resolved, Resolver,
    Row, RowShape, TypeDef, TypeRef, Value,
};
use gqlgate_rbac::Identity;

use crate::errors::invalid_input;
use crate::limits::count_rows;
use crate::read::{rbac_cond, select_list, where_arg};
use crate::runtime::{Projection, RoleView, TableInfo, identity};
use crate::sql::{Condition, combine, quote_ident};

/// The metric enum's values and their TiDB distance functions.
const METRICS: [(&str, &str); 4] = [
    ("COSINE", "VEC_COSINE_DISTANCE"),
    ("L2", "VEC_L2_DISTANCE"),
    ("L1", "VEC_L1_DISTANCE"),
    ("INNER_PRODUCT", "VEC_NEGATIVE_INNER_PRODUCT"),
];

fn distance_function(metric: &str) -> Option<&'static str> {
    METRICS.into_iter().find(|(m, _)| *m == metric).map(|(_, f)| f)
}

/// The readable VECTOR columns of a table.
fn vector_columns(ti: &TableInfo) -> impl Iterator<Item = &Arc<Column>> {
    ti.access.select.iter().flat_map(|s| &s.columns).filter(|c| c.data_type == "vector")
}

/// The types of the nearest-neighbor queries: the shared metric enum and one
/// `<t>_neighbor` per table with a readable vector column.
pub(crate) fn types(rv: &RoleView) -> Vec<TypeDef> {
    let mut types: Vec<TypeDef> =
        rv.tables.values().filter(|ti| vector_columns(ti).next().is_some()).map(|ti| neighbor_type(ti)).collect();
    if !types.is_empty() {
        let value = |m: &str| EnumValueDef { value: m.into(), description: None, deprecation_reason: None };
        types.push(TypeDef::Enum(EnumDef {
            name: "vector_metric".into(),
            description: Some("Vector distance metric.".into()),
            values: METRICS.iter().map(|(m, _)| ((*m).into(), value(m))).collect(),
        }));
    }
    types
}

fn neighbor_type(ti: &TableInfo) -> TypeDef {
    let fields = [
        ("node", FieldDef::key(ti.object_type().non_null(), "node")),
        ("distance", FieldDef::key(TypeRef::named("Float").non_null(), "distance")),
    ];
    TypeDef::Object(ObjectDef {
        name: ti.neighbor_name(),
        description: Some(format!("A {} row paired with its distance from the query vector.", ti.table.name)),
        fields: fields.into_iter().map(|(n, f)| (n.into(), f)).collect(),
        ..Default::default()
    })
}

/// A nearest-neighbor query per readable vector column.
pub(crate) fn vector_fields(rv: &Arc<RoleView>, ti: &Arc<TableInfo>) -> Vec<(Arc<str>, FieldDef)> {
    vector_columns(ti).map(|col| (ti.model.nearest_field(&col.name), nearest_field(rv, ti, col))).collect()
}

fn nearest_field(rv: &Arc<RoleView>, ti: &Arc<TableInfo>, col: &Arc<Column>) -> FieldDef {
    let (view, table, column) = (rv.clone(), ti.clone(), col.clone());
    let shape = RowShape::new(["node", "distance"]);
    let resolver = Resolver::new(move |p| {
        let (rv, ti, col, shape) = (view.clone(), table.clone(), column.clone(), shape.clone());
        let metric = p.args.get("metric").and_then(Value::as_str).unwrap_or("COSINE");
        let started = identity(p.ctx).and_then(|id| {
            let function = distance_function(metric);
            let function = function.ok_or_else(|| invalid_input(format!("unknown vector metric {}", quote(metric))))?;
            Ok((id, function, rv.page_size("first", p.args.get("first").and_then(Value::as_i64))?))
        });
        let (id, function, first) = match started {
            Ok(s) => s,
            Err(e) => return Resolved::err(e),
        };
        let to = p.args.get("to").cloned().unwrap_or_else(|| "".into());
        let where_ = where_arg(p.args).cloned();
        let proj = rv.projection(p.ctx, &p.info, &ti);
        let ctx = p.ctx.clone();
        Resolved::defer(async move {
            let found = rv.run_nearest(&ctx, &ti, &proj, &id, &col, function, to, where_.as_deref(), first).await?;
            let neighbor = |(row, d)| Value::Row(Row::new(shape.clone(), vec![Value::Row(row), d]));
            Ok(Value::list(found.into_iter().map(neighbor).collect()))
        })
    });
    let int = TypeRef::named("Int");
    FieldDef::new(TypeRef::Named(ti.neighbor_name()).non_null().list().non_null(), resolver)
        .costs(Cost::Page("first"))
        .describe(format!(
            "Rows of {} ordered by vector distance of {} to `to` (nearest first).",
            ti.table.name, col.name
        ))
        .arg("to", InputValueDef::new(TypeRef::named("Vector").non_null()).describe("Query vector, e.g. \"[1,2,3]\"."))
        .arg(
            "metric",
            InputValueDef::new(TypeRef::named("vector_metric")).describe("Distance metric (default COSINE)."),
        )
        .arg(
            "first",
            InputValueDef::new(int)
                .describe("Max neighbors (defaults to default_page_size, clamped to max_page_size)."),
        )
        .arg("where", ti.where_arg())
}

impl RoleView {
    /// Runs the top-K vector search: the projected columns plus the distance,
    /// ordered nearest-first, honoring the role's row filter and any where.
    /// The query vector is bound as a parameter.
    #[allow(clippy::too_many_arguments)]
    async fn run_nearest(
        &self,
        ctx: &ExecContext,
        ti: &TableInfo,
        proj: &Projection,
        id: &Identity,
        col: &Column,
        function: &str,
        to: Value,
        where_: Option<&Map>,
        first: i64,
    ) -> Result<Vec<(Row, Value)>, FieldError> {
        let sel = self.select_access(ti)?;
        let user = where_.map(|w| self.where_sql(ti, w, id)).transpose()?;
        // A NULL vector has no distance: it would sort first and violate the
        // non-null `distance` field (nulling the whole result).
        let vector = quote_ident(&col.name);
        let not_null = Condition::new(format!("{vector} IS NOT NULL"), Vec::new());
        let cond = combine([user, rbac_cond(sel, id)?, Some(not_null)]);
        let (list, pad) = select_list(proj);
        let sql = format!(
            "SELECT {list}, {function}({vector}, ?) AS __gqlgate_dist FROM {} WHERE {} ORDER BY __gqlgate_dist ASC \
             LIMIT ?",
            self.qualified(&ti.table),
            cond.sql
        );
        // In text order: the distance precedes the WHERE.
        let mut args = vec![to];
        args.extend(cond.args);
        args.push(first.into());
        let (rows, extras) = self.scan_rows(self.db()?.into(), proj, pad + 1, &sql, &args).await?;
        count_rows(ctx, rows.len())?;
        Ok(rows.into_iter().zip(extras.into_iter().map(|mut e| to_float(e.pop()))).collect())
    }
}

fn to_float(v: Option<Value>) -> Value {
    match v {
        Some(Value::Int(n)) => Value::Float(n as f64),
        Some(Value::Str(s)) => parse_float(&s).into(),
        Some(v @ Value::Float(_)) => v,
        _ => Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_map_to_tidb_functions() {
        assert_eq!(distance_function("COSINE"), Some("VEC_COSINE_DISTANCE"));
        assert_eq!(distance_function("INNER_PRODUCT"), Some("VEC_NEGATIVE_INNER_PRODUCT"));
        assert_eq!(distance_function("cosine"), None);
    }
}
