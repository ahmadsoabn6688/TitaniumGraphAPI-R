//! Checking an operation sent over a WebSocket against a role's schema.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use gqlgate_graphql::ast::{Definition, Document, FragmentDefinition, OperationDefinition, OperationType, Selection};
use gqlgate_graphql::{CODE_VALIDATION_FAILED, GqlError};
use hyper::StatusCode;

use crate::http::status_code;
use crate::respond::{self, Rejected};
use crate::{RoleSchema, State};

/// An operation parsed and validated against one role's schema.
pub(crate) struct Prepared {
    pub st: Arc<State>,
    pub role: Arc<str>,
    pub document: Arc<Document>,
    pub op_type: OperationType,
    /// The polling interval of a subscription.
    pub interval: Duration,
    /// The number of root fields the operation selects (what a query may run
    /// in parallel).
    pub roots: usize,
}

impl Prepared {
    /// The role's schema; present, or there would be no `Prepared`.
    pub fn schema(&self) -> Option<&RoleSchema> {
        self.st.roles.get(&self.role)
    }
}

/// Parses and validates an operation for the role in `st`, the way an HTTP
/// request is checked (depth limit, schema validation), and for a
/// subscription also requires a single root field and looks up its interval.
pub(crate) fn prepare(st: &Arc<State>, role: &Arc<str>, query: &str, op_name: &str) -> Result<Prepared, Vec<GqlError>> {
    // The codes of the HTTP refusals of the same requests.
    let fail = |code: &str, message: String| Err(vec![GqlError::new(message).or_code(code)]);
    let bad = |message: String| fail(&status_code(StatusCode::BAD_REQUEST), message);
    let invalid = |message: String| fail(CODE_VALIDATION_FAILED, message);
    let Some(schema) = st.roles.get(role) else {
        return fail(&status_code(StatusCode::FORBIDDEN), format!("no schema for role {role}"));
    };
    if query.trim().is_empty() {
        return bad("request has no query".into());
    }
    let document = match respond::prepare(st, schema, query) {
        Ok(d) => d,
        Err(Rejected::TooDeep(e)) => return bad(e),
        Err(Rejected::Invalid(errors)) => return Err(errors),
    };
    let operation = match find_operation(&document, op_name) {
        Ok(op) => op,
        Err(e) => return invalid(e),
    };
    let op_type = operation.operation;
    // Validation does not reject an operation whose root type the schema
    // lacks (the executor would, with a vaguer message).
    match op_type {
        OperationType::Subscription if schema.schema.subscription_type().is_none() => {
            return invalid(format!("role {role} has no subscriptions (grant select.subscribe on a table)"));
        }
        OperationType::Mutation if schema.schema.mutation_type().is_none() => {
            return invalid(format!("role {role} has no mutations"));
        }
        _ => {}
    }
    let names = root_field_names(operation, &document);
    let mut interval = Duration::ZERO;
    if op_type == OperationType::Subscription {
        let [name] = names[..] else {
            return invalid(format!("a subscription must select exactly one root field (got {})", names.len()));
        };
        let own = schema.poll_intervals.get(name).copied().filter(|i| !i.is_zero());
        interval = own.unwrap_or_else(|| st.cfg.server.subscriptions.poll_interval());
    }
    let roots = names.len();
    Ok(Prepared { st: st.clone(), role: role.clone(), document, op_type, interval, roots })
}

/// Picks the operation to run, as the executor does.
fn find_operation<'d>(doc: &'d Document, name: &str) -> Result<&'d OperationDefinition, String> {
    let mut found = None;
    for def in &doc.definitions {
        let Definition::Operation(op) = def else { continue };
        if name.is_empty() {
            if found.is_some() {
                return Err("Must provide operation name if query contains multiple operations.".into());
            }
            found = Some(&**op);
        } else if op.name.as_ref().is_some_and(|n| &*n.value == name) {
            found = Some(&**op);
        }
    }
    found.ok_or_else(|| match name {
        "" => "Must provide an operation.".into(),
        name => format!("Unknown operation named {}.", gqlgate_graphql::gofmt::quote(name)),
    })
}

/// The distinct root fields (by response key) of an operation, following
/// fragments.
fn root_field_names<'d>(op: &'d OperationDefinition, doc: &'d Document) -> Vec<&'d str> {
    let mut names = Vec::new();
    let mut seen = HashSet::new();
    let mut fragments: Option<HashMap<&str, &FragmentDefinition>> = None;
    let mut stack = vec![op.selection_set.selections.iter()];
    while let Some(top) = stack.last_mut() {
        match top.next() {
            None => {
                stack.pop();
            }
            Some(Selection::Field(f)) => {
                let name = &*f.name.value;
                if seen.insert((name, f.alias.as_ref().map(|a| &*a.value))) {
                    names.push(name);
                }
            }
            Some(Selection::InlineFragment(f)) => stack.push(f.selection_set.selections.iter()),
            Some(Selection::FragmentSpread(s)) => {
                // Each is followed once, so a cycle ends too.
                let unfollowed = fragments.get_or_insert_with(|| {
                    let definitions = doc.definitions.iter().filter_map(|d| match d {
                        Definition::Fragment(f) => Some((&*f.name.value, &**f)),
                        _ => None,
                    });
                    definitions.collect()
                });
                if let Some(f) = unfollowed.remove(&*s.name.value) {
                    stack.push(f.selection_set.selections.iter());
                }
            }
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_root_field_names() {
        for (q, want) in [
            ("subscription { a }", 1),
            ("subscription { a a }", 1),
            ("subscription { a b }", 2),
            ("subscription { x: a y: a }", 2),
            ("subscription { ... on S { a } ...F } fragment F on S { a }", 1),
            ("subscription { ...F } fragment F on S { a b }", 2),
            ("subscription { ...F } fragment F on S { a ...F }", 1),
        ] {
            let doc = gqlgate_graphql::parse(q).unwrap();
            let op = find_operation(&doc, "").unwrap();
            assert_eq!(root_field_names(op, &doc).len(), want, "{q}");
        }
        let doc = gqlgate_graphql::parse("query A { a } query B { b }").unwrap();
        assert_eq!(
            find_operation(&doc, "").unwrap_err(),
            "Must provide operation name if query contains multiple operations."
        );
        assert_eq!(&*find_operation(&doc, "B").unwrap().name.as_ref().unwrap().value, "B");
        assert_eq!(find_operation(&doc, "C").unwrap_err(), r#"Unknown operation named "C"."#);
        let doc = gqlgate_graphql::parse("fragment F on Q { a }").unwrap();
        assert_eq!(find_operation(&doc, "").unwrap_err(), "Must provide an operation.");
    }
}
