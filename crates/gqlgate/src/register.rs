//! How compiled-in custom code plugs into the gateway.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use gqlgate_auth::RoleResolver;
use gqlgate_schema::{CustomField, MutationHook, ObjectField};

/// The custom code of one gateway. Every `.rs` file in `hooks/src/` fills it
/// from its `register` function:
///
/// ```ignore
/// use gqlgate::prelude::*;
///
/// pub fn register(r: &mut Registry) {
///     r.mutation_hook("no_empty_title", hook_fn(|ev| Box::pin(async move {
///         if ev.values.iter().any(|row| row.get("title").and_then(Value::as_str) == Some("")) {
///             return Err("title must not be empty".into()); // rolls the mutation back
///         }
///         Ok(())
///     })));
/// }
/// ```
///
/// Mutation hooks are referenced by name from the YAML `hooks:` section;
/// custom fields and object fields are mounted automatically.
#[derive(Clone, Default)]
pub struct Registry {
    pub(crate) hooks: BTreeMap<String, Arc<dyn MutationHook>>,
    pub(crate) fields: Vec<CustomField>,
    pub(crate) object_fields: Vec<ObjectField>,
    pub(crate) role_resolver: Option<Arc<dyn RoleResolver>>,
}

impl Registry {
    /// Registers a named lifecycle hook. The name is what the YAML `hooks:`
    /// section references.
    ///
    /// # Panics
    /// When the name is taken: a build-time mistake should fail loudly, not
    /// shadow silently.
    pub fn mutation_hook(&mut self, name: impl Into<String>, hook: Arc<dyn MutationHook>) {
        let name = name.into();
        assert!(!self.hooks.contains_key(&name), "gqlgate/register: mutation hook {name:?} registered twice");
        self.hooks.insert(name, hook);
    }

    /// Registers a root query/mutation field. It is mounted on the schemas of
    /// its `allowed_roles` (all roles if empty).
    pub fn custom_field(&mut self, field: CustomField) {
        self.fields.push(field);
    }

    /// Attaches a computed field to a generated table type, e.g.
    /// `users.avatar_url`. It is mounted for every role in `allowed_roles`
    /// (all roles if empty) that can read the table and every column in
    /// `requires`. Prefer [`ObjectFieldResolver::Batch`] for fields that query
    /// the database or a service: one call per wave of rows instead of one
    /// per row. Registering the same table and name twice fails at startup.
    ///
    /// [`ObjectFieldResolver::Batch`]: gqlgate_schema::ObjectFieldResolver::Batch
    pub fn object_field(&mut self, field: ObjectField) {
        self.object_fields.push(field);
    }

    /// Registers a custom token -> role mapping. It takes precedence over
    /// `jwt.role_lookup` and `jwt.role_claim`.
    ///
    /// # Panics
    /// When one is registered already.
    pub fn role_resolver(&mut self, resolver: Arc<dyn RoleResolver>) {
        assert!(self.role_resolver.is_none(), "gqlgate/register: role resolver registered twice");
        self.role_resolver = Some(resolver);
    }
}

impl fmt::Debug for Registry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let fields: Vec<_> = self.fields.iter().map(|f| &f.name).collect();
        let object_fields: Vec<_> = self.object_fields.iter().map(|f| format!("{}.{}", f.table, f.name)).collect();
        f.debug_struct("Registry")
            .field("hooks", &self.hooks.keys())
            .field("fields", &fields)
            .field("object_fields", &object_fields)
            .field("role_resolver", &self.role_resolver.is_some())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use gqlgate_schema::hook_fn;

    use super::*;

    fn noop() -> Arc<dyn MutationHook> {
        hook_fn(|_| Box::pin(async { Ok(()) }))
    }

    #[test]
    #[should_panic(expected = "mutation hook \"dup\" registered twice")]
    fn registry_duplicate_panics() {
        let mut r = Registry::default();
        r.mutation_hook("dup", noop());
        r.mutation_hook("dup", noop());
    }

    #[test]
    fn registry_copies_are_isolated() {
        let mut r = Registry::default();
        r.mutation_hook("a", noop());
        let mut copy = r.clone();
        copy.hooks.clear();
        copy.mutation_hook("b", noop());
        assert_eq!(r.hooks.keys().collect::<Vec<_>>(), ["a"]);
    }
}
