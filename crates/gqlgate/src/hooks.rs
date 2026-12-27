//! Resolves the YAML hook wiring against the registry.

use std::sync::Arc;

use gqlgate_config::{Config, quote};
use gqlgate_schema::{Hooks, MutationOp, validate_object_fields};

use crate::error::{GateError, bail};
use crate::register::Registry;

/// The hooks the schema builder consumes. A hook name referenced in YAML with
/// no registered implementation, and malformed custom fields, are startup
/// errors.
pub(crate) fn build_hooks(cfg: &Config, registry: &Registry) -> Result<Hooks, GateError> {
    validate_object_fields(cfg, &registry.object_fields).map_err(GateError::new)?;

    let mut hooks = Hooks::default();
    for (table, th) in &cfg.hooks.tables {
        let Some(th) = th else { continue };
        let specs = [
            (MutationOp::Insert, &th.before_insert, "before_insert"),
            (MutationOp::Insert, &th.after_insert, "after_insert"),
            (MutationOp::Update, &th.before_update, "before_update"),
            (MutationOp::Update, &th.after_update, "after_update"),
            (MutationOp::Delete, &th.before_delete, "before_delete"),
            (MutationOp::Delete, &th.after_delete, "after_delete"),
        ];
        for (op, names, timing) in specs {
            let target = if timing.starts_with("before") { &mut hooks.before } else { &mut hooks.after };
            for name in names {
                let Some(hook) = registry.hooks.get(name) else {
                    // The Go gateway names its register.MutationHook here.
                    bail!(
                        "hooks.tables.{table}.{timing} references hook {}, which no file in the hooks/ directory registers (Registry::mutation_hook)",
                        quote(name)
                    );
                };
                target.entry((table.clone(), op)).or_default().push(Arc::clone(hook));
            }
        }
    }

    for f in &registry.fields {
        if let Some(role) = f.allowed_roles.iter().find(|r| !cfg.roles.contains_key(*r)) {
            bail!("custom field {} allows role {}, which is not defined under roles:", quote(&f.name), quote(role));
        }
    }
    hooks.fields.clone_from(&registry.fields);
    hooks.object_fields.clone_from(&registry.object_fields);
    Ok(hooks)
}

#[cfg(test)]
mod tests {
    use gqlgate_config::TableHooks;
    use gqlgate_graphql::{FieldDef, Resolver, TypeRef, Value};
    use gqlgate_schema::{CustomField, ObjectField, ObjectFieldResolver, Operation, hook_fn};

    use super::*;

    fn base_config() -> Config {
        let mut cfg = Config::default();
        for role in ["admin", "author"] {
            cfg.roles.insert(role.into(), Some(Default::default()));
        }
        cfg
    }

    fn hooks_on(table: &str, th: TableHooks) -> Config {
        let mut cfg = base_config();
        cfg.hooks.tables.insert(table.into(), Some(th));
        cfg
    }

    fn string() -> TypeRef {
        TypeRef::named("String")
    }

    fn custom_field(allowed_roles: &[&str]) -> Registry {
        let mut r = Registry::default();
        r.custom_field(CustomField {
            name: "x".into(),
            operation: Operation::Query,
            allowed_roles: allowed_roles.iter().map(|r| r.to_string()).collect(),
            field: FieldDef::new(string(), Resolver::Default),
            types: Vec::new(),
        });
        r
    }

    fn object_field(table: &str, name: &str) -> ObjectField {
        ObjectField {
            table: table.into(),
            name: name.into(),
            allowed_roles: Vec::new(),
            requires: Vec::new(),
            ty: string(),
            args: Default::default(),
            description: String::new(),
            deprecation_reason: String::new(),
            types: Vec::new(),
            resolver: ObjectFieldResolver::Row(Arc::new(|_| Box::pin(async { Ok(Value::from("x")) }))),
        }
    }

    #[test]
    fn unknown_hook_name() {
        let th = TableHooks { before_insert: vec!["missing_hook".into()], ..Default::default() };
        let err = build_hooks(&hooks_on("posts", th), &Registry::default()).err().unwrap();
        assert_eq!(
            err.to_string(),
            "hooks.tables.posts.before_insert references hook \"missing_hook\", which no file in the hooks/ \
             directory registers (Registry::mutation_hook)"
        );
    }

    #[test]
    fn resolves_registered_names() {
        let mut r = Registry::default();
        for name in ["h", "g"] {
            r.mutation_hook(name, hook_fn(|_| Box::pin(async { Ok(()) })));
        }
        let names = |n: &[&str]| n.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let th = TableHooks {
            before_insert: names(&["h", "g"]),
            after_insert: names(&["h"]),
            before_update: names(&["h"]),
            after_delete: names(&["g"]),
            ..Default::default()
        };
        let hooks = build_hooks(&hooks_on("posts", th), &r).unwrap();
        let count = |m: &std::collections::BTreeMap<(String, MutationOp), Vec<_>>, op| {
            m.get(&("posts".to_owned(), op)).map_or(0, Vec::len)
        };
        let ops = [MutationOp::Insert, MutationOp::Update, MutationOp::Delete];
        assert_eq!(ops.map(|op| count(&hooks.before, op)), [2, 1, 0]);
        assert_eq!(ops.map(|op| count(&hooks.after, op)), [1, 0, 1]);
    }

    #[test]
    fn custom_field_validation() {
        let err = build_hooks(&base_config(), &custom_field(&["ghost"])).err().unwrap();
        assert_eq!(err.to_string(), "custom field \"x\" allows role \"ghost\", which is not defined under roles:");
        for roles in [&["admin"][..], &[]] {
            assert_eq!(build_hooks(&base_config(), &custom_field(roles)).unwrap().fields.len(), 1);
        }
    }

    #[test]
    fn object_fields_are_validated_together() {
        let mut r = Registry::default();
        r.object_field(object_field("users", "badge"));
        r.object_field(object_field("posts", "score"));
        assert_eq!(build_hooks(&base_config(), &r).unwrap().object_fields.len(), 2);
        r.object_field(object_field("users", "badge"));
        let err = build_hooks(&base_config(), &r).err().unwrap();
        assert!(err.to_string().contains("registered twice"), "{err}");
    }
}
