//! The generated mutation root fields of one table, their input types and
//! the mutation response types.

use std::sync::Arc;

use gqlgate_config::{self as config, MUTATION_RESPONSE_SHARED};
use gqlgate_graphql::{
    ExecContext, FieldDef, FieldError, Fields, InputObjectDef, InputValueDef, Map, ObjectDef, Resolved, Resolver, Row,
    SchemaDef, TypeDef, TypeRef, Value,
};
use gqlgate_rbac::{Identity, OpAccess};

use crate::aggregate::count_scalar;
use crate::builder::{OptionalFields, unique_lookups};
use crate::errors::invalid_input;
use crate::hooks::Operation;
use crate::mutate::WriteOpts;
use crate::read::key_cond;
use crate::runtime::{Projection, RoleView, TableInfo, identity};
use crate::scalars::{scalar_for, type_of};

/// The interface every `<t>_mutation_response` implements (so `... on
/// mutation_response` keeps working), or, under schema_gen.mutation_response:
/// shared, the one object type every bulk mutation returns.
pub(crate) const MUTATION_RESPONSE: &str = "mutation_response";
const AFFECTED_ROWS: &str = "affected_rows";
const RETURNING: &str = "returning";
const AFFECTED_ROWS_DOC: &str = "Number of rows the mutation wrote.";

pub(crate) fn affected_rows_field(count: TypeRef, description: &str) -> (Arc<str>, FieldDef) {
    (AFFECTED_ROWS.into(), FieldDef::key(count.non_null(), AFFECTED_ROWS).describe(description))
}

/// The single response object of schema_gen.mutation_response: shared.
pub(crate) fn shared_response(count: TypeRef) -> TypeDef {
    TypeDef::Object(ObjectDef {
        name: MUTATION_RESPONSE.into(),
        description: Some("The result of a bulk insert/update/delete.".into()),
        fields: Fields::from_iter([affected_rows_field(count, AFFECTED_ROWS_DOC)]),
        ..Default::default()
    })
}

fn shared_mode(rv: &RoleView) -> bool {
    rv.shared.cfg.schema_gen.mutation_response == MUTATION_RESPONSE_SHARED
}

/// Whether this role's mutation responses for the table carry `returning`:
/// the role must read the table, and the rows are found again by primary key
/// (it need not be readable).
fn returning_available(rv: &RoleView, ti: &TableInfo) -> bool {
    !shared_mode(rv) && ti.access.select.is_some() && !ti.table.primary_key.is_empty()
}

/// The table's bulk mutation result, defining its type on first use:
/// affected_rows plus, when available, `returning`, the written rows as the
/// role may read them, with every relationship of the row type.
fn response_type(rv: &RoleView, ti: &TableInfo, def: &mut SchemaDef) -> TypeRef {
    let own = rv.shared.names.mut_resp.get(&ti.table.name).filter(|_| !shared_mode(rv));
    let Some(name) = own else { return TypeRef::named(MUTATION_RESPONSE).non_null() };
    if !def.types.contains_key(name) {
        let count = count_scalar(&rv.shared.cfg);
        let mut fields = Fields::from_iter([affected_rows_field(count, AFFECTED_ROWS_DOC)]);
        if returning_available(rv, ti) {
            let returning = FieldDef::key(ti.rows_type(), RETURNING).describe(
                "The written rows (deleted rows as they were), read inside the mutation's transaction through your \
                 select permission: rows it hides are written but not returned.",
            );
            fields.insert(RETURNING.into(), returning);
        }
        def.add(TypeDef::Object(ObjectDef {
            name: name.clone(),
            description: Some(format!("Result of a bulk mutation on {}.", ti.table.name)),
            interfaces: vec![MUTATION_RESPONSE.into()],
            fields,
            is_type_of: None,
        }));
    }
    TypeRef::Named(name.clone()).non_null()
}

/// The columns of a write a client may set: the writable ones minus presets
/// and generated columns (the database rejects any client-supplied value).
fn settable(oa: &OpAccess) -> impl Iterator<Item = &Arc<gqlgate_catalog::Column>> {
    oa.columns.iter().filter(|c| !c.generated && !oa.presets.iter().any(|p| p.column.name == c.name))
}

/// Defines an input type; None when no client-settable column remains.
fn input_type(def: &mut SchemaDef, name: String, fields: Vec<(Arc<str>, InputValueDef)>) -> Option<TypeRef> {
    if fields.is_empty() {
        return None;
    }
    let name: Arc<str> = name.into();
    def.add(TypeDef::InputObject(InputObjectDef {
        name: name.clone(),
        description: None,
        fields: fields.into_iter().collect(),
        ..Default::default()
    }));
    Some(TypeRef::Named(name).non_null())
}

fn insert_input(ti: &TableInfo, oa: &OpAccess, def: &mut SchemaDef) -> Option<TypeRef> {
    let fields = settable(oa).map(|c| {
        let ty = type_of(scalar_for(c));
        let optional = c.nullable || c.has_default || c.auto_increment;
        (ti.field_of(&c.name), InputValueDef::new(if optional { ty } else { ty.non_null() }))
    });
    input_type(def, format!("{}_insert_input", ti.type_name), fields.collect())
}

fn set_input(ti: &TableInfo, oa: &OpAccess, def: &mut SchemaDef) -> Option<TypeRef> {
    let fields = settable(oa).map(|c| (ti.field_of(&c.name), InputValueDef::new(type_of(scalar_for(c)))));
    input_type(def, format!("{}_set_input", ti.type_name), fields.collect())
}

/// What a mutation resolver works on.
struct Call {
    rv: Arc<RoleView>,
    ti: Arc<TableInfo>,
    ctx: ExecContext,
    id: Arc<Identity>,
    args: Arc<Map>,
    /// Set when the written rows are to be read back.
    returning: Option<Arc<Projection>>,
}

impl Call {
    fn map_arg(&self, name: &str) -> Result<&Map, FieldError> {
        let not_an_object = || invalid_input(format!("argument {name:?} must be an object"));
        self.args.get(name).and_then(Value::as_map).ok_or_else(not_an_object)
    }
    fn opts(&self, key_cols: Option<&[Arc<str>]>) -> WriteOpts {
        WriteOpts { returning: self.returning.clone(), key_cols: key_cols.map(<[_]>::to_vec) }
    }
}

type Written = Result<(u64, Vec<Row>), FieldError>;

/// What a mutation field answers with.
#[derive(Clone, Copy, PartialEq)]
enum Answer {
    /// The response object. The rows are only read back when the client
    /// selected `returning`.
    Bulk,
    /// The one row, or null when the select permission hides it.
    Row,
}

fn resolver<F, Fut>(rv: &Arc<RoleView>, ti: &Arc<TableInfo>, answer: Answer, run: F) -> Resolver
where
    F: Fn(Call) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Written> + Send + 'static,
{
    let (rv, ti) = (rv.clone(), ti.clone());
    Resolver::new(move |p| {
        let id = match identity(p.ctx) {
            Ok(id) => id,
            Err(e) => return Resolved::err(e),
        };
        let read_back = match answer {
            Answer::Row => true,
            Answer::Bulk => {
                returning_available(&rv, &ti) && p.info.selected().iter().any(|f| &*f.name.value == RETURNING)
            }
        };
        let written = run(Call {
            rv: rv.clone(),
            ti: ti.clone(),
            ctx: p.ctx.clone(),
            id,
            args: p.args.clone(),
            returning: read_back.then(|| rv.projection(p.ctx, &p.info, &ti)),
        });
        Resolved::defer(async move {
            let (affected, rows) = written.await?;
            let mut rows = rows.into_iter().map(Value::Row);
            Ok(match answer {
                Answer::Row => rows.next().unwrap_or_default(),
                Answer::Bulk => Value::map(Map::from([
                    (AFFECTED_ROWS.into(), affected.into()),
                    (RETURNING.into(), Value::list(rows.collect())),
                ])),
            })
        })
    })
}

/// Adds the role's mutation root fields for one table, and the types they
/// need.
pub(crate) fn mutation_fields(
    rv: &Arc<RoleView>,
    ti: &Arc<TableInfo>,
    def: &mut SchemaDef,
    fields: &mut Fields,
    optional: &mut OptionalFields,
) {
    insert_fields(rv, ti, def, fields);
    // Updates and deletes find their rows through the read surface.
    if ti.access.select.is_some() {
        update_fields(rv, ti, def, fields, optional);
        delete_fields(rv, ti, def, fields, optional);
    }
}

fn insert_fields(rv: &Arc<RoleView>, ti: &Arc<TableInfo>, def: &mut SchemaDef, fields: &mut Fields) {
    let Some(input) = ti.access.insert.as_ref().and_then(|oa| insert_input(ti, oa, def)) else { return };
    let tn = &ti.table.name;
    let run = resolver(rv, ti, Answer::Bulk, |c| async move {
        let objects = c.args.get("objects").and_then(Value::as_list).unwrap_or_default();
        c.rv.run_insert(&c.ctx, &c.ti, &c.id, objects, c.returning.clone()).await
    });
    fields.insert(
        ti.model.root_name(config::ROOT_INSERT),
        FieldDef::new(response_type(rv, ti, def), run)
            .describe(format!("Insert rows into {tn}."))
            .arg("objects", InputValueDef::new(input.clone().list().non_null())),
    );
    // insert_one returns the inserted row, so it needs read access and a
    // readable primary key.
    if ti.pk_exposable() {
        let run = resolver(rv, ti, Answer::Row, |c| async move {
            let object = c.args.get("object").cloned().unwrap_or_default();
            c.rv.run_insert(&c.ctx, &c.ti, &c.id, &[object], c.returning.clone()).await
        });
        fields.insert(
            ti.model.root_name(config::ROOT_INSERT_ONE),
            FieldDef::new(ti.object_type(), run)
                .describe(format!("Insert one row into {tn} and return it (null if your select filter hides it)."))
                .arg("object", InputValueDef::new(input)),
        );
    }
}

fn update_fields(
    rv: &Arc<RoleView>,
    ti: &Arc<TableInfo>,
    def: &mut SchemaDef,
    fields: &mut Fields,
    optional: &mut OptionalFields,
) {
    let Some(set) = ti.access.update.as_ref().and_then(|oa| set_input(ti, oa, def)) else { return };
    let set = InputValueDef::new(set);
    let tn = &ti.table.name;
    let run = resolver(rv, ti, Answer::Bulk, |c| async move {
        let cond = c.rv.where_sql(&c.ti, c.map_arg("where")?, &c.id)?;
        c.rv.run_update(&c.ctx, &c.ti, &c.id, c.map_arg("_set")?, cond, c.opts(None)).await
    });
    fields.insert(
        ti.model.root_name(config::ROOT_UPDATE),
        FieldDef::new(response_type(rv, ti, def), run)
            .describe(format!(
                "Update rows of {tn} matching the filter (use where: {{}} to target all permitted rows)."
            ))
            .arg("where", InputValueDef::new(ti.where_arg().ty.non_null()))
            .arg("_set", set.clone()),
    );

    let by_key = |cols: &[Arc<str>], key: Option<Vec<Arc<str>>>, desc: String| {
        let cols = cols.to_vec();
        let mut args = ti.key_args(&cols);
        args.insert("_set".into(), set.clone());
        let run = resolver(rv, ti, Answer::Row, move |c| {
            let (cols, key) = (cols.clone(), key.clone());
            async move {
                let cond = key_cond(&c.ti, &cols, &c.args)?;
                c.rv.run_update(&c.ctx, &c.ti, &c.id, c.map_arg("_set")?, cond, c.opts(key.as_deref())).await
            }
        });
        FieldDef { args, ..FieldDef::new(ti.object_type(), run) }.describe(desc)
    };
    if ti.pk_exposable() {
        let desc = format!("Update one row of {tn} by primary key and return it.");
        fields.insert(ti.model.root_name(config::ROOT_UPDATE_BY_PK), by_key(&ti.table.primary_key, None, desc));
    }
    for (uk, names) in unique_lookups(rv, ti) {
        let Some(name) = &names.update else { continue };
        let desc = format!(
            "Update one row of {tn} by its unique key {} ({}) and return it; _set may change the key itself.",
            uk.name,
            uk.columns.join(", ")
        );
        fields.insert(name.clone(), by_key(&uk.columns, Some(uk.columns.clone()), desc));
        optional.insert((Operation::Mutation.as_str(), name.clone()));
    }
}

fn delete_fields(
    rv: &Arc<RoleView>,
    ti: &Arc<TableInfo>,
    def: &mut SchemaDef,
    fields: &mut Fields,
    optional: &mut OptionalFields,
) {
    if ti.access.delete.is_none() {
        return;
    }
    let tn = &ti.table.name;
    let run = resolver(rv, ti, Answer::Bulk, |c| async move {
        let cond = c.rv.where_sql(&c.ti, c.map_arg("where")?, &c.id)?;
        c.rv.run_delete(&c.ctx, &c.ti, &c.id, cond, c.opts(None)).await
    });
    fields.insert(
        ti.model.root_name(config::ROOT_DELETE),
        FieldDef::new(response_type(rv, ti, def), run)
            .describe(format!(
                "Delete rows of {tn} matching the filter (use where: {{}} to target all permitted rows)."
            ))
            .arg("where", InputValueDef::new(ti.where_arg().ty.non_null())),
    );

    // The delete filter decides the row; the select filter only whether it is
    // shown (read in the same transaction).
    let by_key = |cols: &[Arc<str>], key: Option<Vec<Arc<str>>>, desc: String| {
        let cols = cols.to_vec();
        let args = ti.key_args(&cols);
        let run = resolver(rv, ti, Answer::Row, move |c| {
            let (cols, key) = (cols.clone(), key.clone());
            async move {
                let cond = key_cond(&c.ti, &cols, &c.args)?;
                c.rv.run_delete(&c.ctx, &c.ti, &c.id, cond, c.opts(key.as_deref())).await
            }
        });
        FieldDef { args, ..FieldDef::new(ti.object_type(), run) }.describe(desc)
    };
    if ti.pk_exposable() {
        let desc = format!("Delete one row of {tn} by primary key and return it.");
        fields.insert(ti.model.root_name(config::ROOT_DELETE_BY_PK), by_key(&ti.table.primary_key, None, desc));
    }
    for (uk, names) in unique_lookups(rv, ti) {
        let Some(name) = &names.delete else { continue };
        let desc =
            format!("Delete one row of {tn} by its unique key {} ({}) and return it.", uk.name, uk.columns.join(", "));
        fields.insert(name.clone(), by_key(&uk.columns, Some(uk.columns.clone()), desc));
        optional.insert((Operation::Mutation.as_str(), name.clone()));
    }
}
