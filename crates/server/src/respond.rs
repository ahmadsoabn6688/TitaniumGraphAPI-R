//! Executing one operation and turning its result into response bytes, the
//! same for HTTP requests and for operations of a WebSocket.

use std::sync::Arc;
use std::time::{Duration, Instant};

use gqlgate_graphql::ast::{Definition, Document, OperationDefinition};
use gqlgate_graphql::exec::write_json_str;
use gqlgate_graphql::{ExecContext, ExecParams, GqlError, Map, Response, execute};
use gqlgate_rbac::Identity;
use gqlgate_schema::{CODE_INTERNAL_ERROR, CODE_RESPONSE_TOO_LARGE, CODE_TIMEOUT, ResponseTracker};

use crate::limits::{check_document, check_operation};
use crate::request::GraphqlRequest;
use crate::{ContextExt, RoleSchema, State, introspection};

/// Ends an error message when a mutation of the request has committed
/// nonetheless.
const MUTATION_APPLIED_NOTE: &str = " (the mutation itself was applied; do not retry it)";
/// The `extensions` flag on the errors of a request whose mutation committed.
const MUTATION_APPLIED: &str = "mutation_applied";

/// The `extensions.code` of a request over server.max_query_depth,
/// max_operations, max_aliases or max_query_cost.
pub(crate) const CODE_QUERY_TOO_COMPLEX: &str = "query_too_complex";
/// The `extensions.code` of an introspection the caller's role may not make.
pub(crate) const CODE_INTROSPECTION_DISABLED: &str = "introspection_disabled";

/// Why a document cannot be executed.
#[derive(Debug)]
pub(crate) enum Rejected {
    /// Refused before it runs, for the reason with this code.
    Refused { code: &'static str, message: String },
    /// Syntax or validation errors.
    Invalid(Vec<GqlError>),
}

impl Rejected {
    fn too_complex(message: String) -> Self {
        Self::Refused { code: CODE_QUERY_TOO_COMPLEX, message }
    }

    /// As GraphQL errors.
    pub fn into_errors(self) -> Vec<GqlError> {
        match self {
            Self::Refused { code, message } => vec![coded(code, message)],
            Self::Invalid(errors) => errors,
        }
    }
}

/// An error with an `extensions.code`.
fn coded(code: &str, message: impl Into<String>) -> GqlError {
    GqlError::new(message).or_code(code)
}

/// The parsed and validated document of a request, from the role's cache
/// when it was seen before, once it is clear that it may run: within
/// server.max_query_depth, max_operations, max_aliases and max_query_cost,
/// and not introspecting for a role that may not.
pub(crate) fn prepare(st: &State, role: &RoleSchema, request: &GraphqlRequest) -> Result<Arc<Document>, Rejected> {
    let (query, server) = (&*request.query, &st.cfg.server);
    let doc = match role.documents.get_or_prepare(&role.schema, query) {
        // The checks are not worth remembering: they cost less than the
        // cache lookup.
        Ok(doc) => doc,
        // Too complex is the more important thing to say about a document
        // that is also invalid; about a syntax error there is nothing to add.
        Err(errors) => {
            return Err(match gqlgate_graphql::parse(query).map(|doc| check_document(&doc, server)) {
                Ok(Err(too_complex)) => Rejected::too_complex(too_complex),
                _ => Rejected::Invalid(errors),
            });
        }
    };
    check_document(&doc, server).map_err(Rejected::too_complex)?;
    // Refused before anything runs or is looked up for it, the cached
    // introspection responses included.
    if !role.introspectable && introspection::selects_schema(&doc) {
        let message = "introspection (__schema, __type) is disabled for this role".into();
        return Err(Rejected::Refused { code: CODE_INTROSPECTION_DISABLED, message });
    }
    // An operation that is not there is the executor's error to report.
    if let Ok(op) = find_operation(&doc, &request.operation_name) {
        check_operation(&role.schema, &doc, op, &request.variables, &st.cfg).map_err(Rejected::too_complex)?;
    }
    Ok(doc)
}

/// Picks the operation to run, as the executor does.
pub(crate) fn find_operation<'d>(doc: &'d Document, name: &str) -> Result<&'d OperationDefinition, String> {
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

/// One operation, ready to run.
pub(crate) struct Operation<'a> {
    pub st: &'a State,
    pub role: &'a RoleSchema,
    pub id: &'a Arc<Identity>,
    pub document: Arc<Document>,
    /// Empty = none.
    pub name: &'a str,
    pub variables: Map,
}

/// database.query_timeout_seconds, or 30s.
pub(crate) fn query_timeout(st: &State) -> Duration {
    let seconds = u64::try_from(st.cfg.database.query_timeout_seconds).unwrap_or(0);
    Duration::from_secs(if seconds > 0 { seconds } else { 30 })
}

/// Runs the operation in a fresh request context (the caller's identity, the
/// query timeout, new relationship dataloaders, the response row budget and
/// the cap on concurrent root fields) and appends the encoded result.
///
/// Dropping the future stops the execution, database statements included.
pub(crate) async fn run(op: Operation<'_>, ext: &ContextExt, out: &mut Vec<u8>) {
    let started = Instant::now();
    let server = &op.st.cfg.server;
    let introspection = introspection::Key::of(&op.document, op.name, &op.variables);
    if let Some(body) = introspection.as_ref().and_then(|k| op.role.introspection.get(k)) {
        log(op.st, &op.id.role, op.name, started, 0);
        return out.extend_from_slice(&body);
    }
    let start = out.len();
    let tracker = Arc::new(ResponseTracker::new(server.response_row_limit().unwrap_or(0)));
    let context = ExecContext::builder()
        .data(op.id.clone())
        .data(tracker.clone())
        .parallelism(usize::try_from(server.max_parallel_root_fields).unwrap_or(1));
    let execution = execute(ExecParams {
        schema: op.role.schema.clone(),
        document: op.document,
        operation_name: (!op.name.is_empty()).then(|| op.name.to_owned()),
        variables: op.variables,
        context: ext(context).build(),
    });
    let mut response = match tokio::time::timeout(query_timeout(op.st), execution).await {
        Ok(response) => response,
        Err(_) => timed_out(tracker.committed()),
    };
    if tracker.exceeded() {
        limit_response(&mut response, tracker.committed());
    }
    if tracker.committed() {
        flag_applied(&mut response);
    }
    code_unclassified(&mut response);
    log(op.st, &op.id.role, op.name, started, response.errors.len());
    encode(&response, server.response_byte_limit(), tracker.committed(), out);
    if let Some(key) = introspection.filter(|_| response.errors.is_empty()) {
        op.role.introspection.put(key, &out[start..]);
    }
}

/// The result of a request rejected before execution.
pub(crate) fn reject(
    st: &State,
    role: &str,
    operation: &str,
    started: Instant,
    errors: Vec<GqlError>,
    out: &mut Vec<u8>,
) {
    log(st, role, operation, started, errors.len());
    encode(&Response::from_errors(errors), st.cfg.server.response_byte_limit(), false, out);
}

fn log(st: &State, role: &str, operation: &str, started: Instant, errors: usize) {
    if st.cfg.server.debug {
        tracing::debug!(role, operation, duration = ?started.elapsed(), errors, "graphql");
    }
}

/// The result of an execution cut off by the query timeout. The message is
/// the one clients of the Go gateway know; the code spares them from
/// matching it. A mutation field that committed before the time ran out (its
/// result is lost) must not look like one that failed.
fn timed_out(committed: bool) -> Response {
    let mut e = GqlError::new("context deadline exceeded");
    let mut ext = Map::new();
    ext.insert("code".into(), CODE_TIMEOUT.into());
    if committed {
        note_applied(&mut e.message, &mut ext);
    }
    e.extensions = Some(Arc::new(ext));
    Response::from_errors(vec![e])
}

fn note_applied(message: &mut String, ext: &mut Map) {
    message.push_str(MUTATION_APPLIED_NOTE);
    ext.insert(MUTATION_APPLIED.into(), true.into());
}

/// Marks every error of a request in which a mutation committed. Each
/// mutation root field commits on its own, so a later field that fails (or a
/// read under a `returning`) leaves the earlier writes in place, and null
/// propagation can make `data` null: the flag is then the only sign of them.
fn flag_applied(response: &mut Response) {
    for e in &mut response.errors {
        let mut ext = e.extensions.as_deref().cloned().unwrap_or_default();
        ext.insert(MUTATION_APPLIED.into(), true.into());
        e.extensions = Some(Arc::new(ext));
    }
}

/// Gives every error that has no code `internal_error`: the gateway, its
/// engine and the hooks code what they report, so one without is a fault the
/// gateway did not foresee.
fn code_unclassified(response: &mut Response) {
    let errors = std::mem::take(&mut response.errors);
    response.errors = errors.into_iter().map(|e| e.or_code(CODE_INTERNAL_ERROR)).collect();
}

/// Turns a request that ran over server.max_response_rows into a failure:
/// the partial data is dropped (one response_too_large error stays) unless a
/// mutation already committed. Then the partial result is kept, and every
/// response_too_large error says the mutation was applied: rows a mutation's
/// result reads after its commit (relationships under `returning`) can go
/// over, and null propagation can leave data null, so the error is the only
/// sign of the write, and a client must not retry it.
fn limit_response(response: &mut Response, committed: bool) {
    let over = |e: &GqlError| e.code() == Some(CODE_RESPONSE_TOO_LARGE);
    if committed {
        for e in response.errors.iter_mut().filter(|e| over(e)) {
            let mut ext = e.extensions.as_deref().cloned().unwrap_or_default();
            note_applied(&mut e.message, &mut ext);
            e.extensions = Some(Arc::new(ext));
        }
        return;
    }
    response.clear_data();
    let mut seen = false;
    response.errors.retain(|e| !over(e) || !std::mem::replace(&mut seen, true));
}

/// Appends the response as JSON, or a response_too_large error when it is
/// longer than `max_bytes` (0 = unlimited).
fn encode(response: &Response, max_bytes: Option<u64>, committed: bool, out: &mut Vec<u8>) {
    let start = out.len();
    response.write_json(out);
    let size = out.len() - start;
    if let Some(max) = max_bytes.and_then(|max| usize::try_from(max).ok())
        && size > max
    {
        out.truncate(start);
        write_too_large(size, max, committed, out);
    }
}

/// The response sent instead of one over server.max_response_bytes.
fn write_too_large(size: usize, limit: usize, committed: bool, out: &mut Vec<u8>) {
    let mut message = format!(
        "response too large: {size} bytes exceeds server.max_response_bytes ({limit}); ask for fewer rows or fields"
    );
    let mut ext = Map::new();
    ext.insert("code".into(), CODE_RESPONSE_TOO_LARGE.into());
    if committed {
        note_applied(&mut message, &mut ext);
    }
    out.extend_from_slice(br#"{"data":null,"errors":[{"extensions":"#);
    gqlgate_graphql::exec::write_json(&ext.into(), out);
    out.extend_from_slice(br#","message":"#);
    write_json_str(&message, out);
    out.extend_from_slice(b"}]}");
}

#[cfg(test)]
mod tests {
    use gqlgate_graphql::exec::parse_json;
    use gqlgate_graphql::{FieldError, Resolved};

    use super::*;
    use crate::tests::support::{field, run_query, schema};

    fn json(response: &Response) -> String {
        String::from_utf8(response.to_json()).unwrap()
    }

    /// An error of a deferred (batched) resolver keeps its code.
    #[tokio::test]
    async fn test_restore_extensions_from_thunk_errors() {
        let coded =
            field("Int", |_| Resolved::defer(async { Err(FieldError::coded(CODE_RESPONSE_TOO_LARGE, "too many")) }));
        let plain = field("Int", |_| Resolved::defer(async { Err("plain".into()) }));
        let s = schema(vec![("Query", vec![("coded", coded), ("plain", plain)])]);
        let r = run_query(&s, "{ coded plain }").await;
        assert_eq!(r.errors[0].code(), Some(CODE_RESPONSE_TOO_LARGE));
        assert!(r.errors[1].extensions.is_none());
    }

    #[tokio::test]
    async fn test_limit_result() {
        let limit_error = FieldError::coded(CODE_RESPONSE_TOO_LARGE, "limit");
        let over = |e: &FieldError| {
            let e = e.clone();
            field("Int", move |_| Resolved::err(e.clone()))
        };
        let s = schema(vec![(
            "Query",
            vec![
                ("posts", field("Int", |_| Resolved::ok(3))),
                ("a", over(&limit_error)),
                ("b", over(&limit_error)),
                ("c", over(&"other".into())),
            ],
        )]);
        let mut r = run_query(&s, "{ posts a b c }").await;
        limit_response(&mut r, false);
        assert!(!r.has_data());
        let messages: Vec<_> = r.errors.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(messages, ["limit", "other"], "a query over the limit returns no data and one limit error");

        let mut r = run_query(&s, "{ posts a b c }").await;
        limit_response(&mut r, true);
        assert!(r.has_data(), "a committed mutation's partial result must be kept");
        // The limit errors say the write happened (data may be null after
        // null propagation, so they are the only sign of it).
        for e in &r.errors[..2] {
            assert_eq!(e.message, "limit (the mutation itself was applied; do not retry it)");
            assert_eq!(e.extensions.as_ref().unwrap().get("mutation_applied"), Some(&true.into()));
        }
        assert_eq!(r.errors[2].message, "other");
        assert!(r.errors[2].extensions.is_none());
        assert!(!limit_error.extensions.unwrap().contains_key("mutation_applied"), "a shared map was modified");
    }

    #[tokio::test]
    async fn every_error_tells_about_a_commit() {
        let coded = field("Int", |_| Resolved::err(FieldError::coded("data_too_long", "too long")));
        let plain = field("Int", |_| Resolved::err("plain"));
        let s = schema(vec![("Query", vec![("a", coded), ("b", plain)])]);
        let mut r = run_query(&s, "{ a b }").await;
        flag_applied(&mut r);
        for e in &r.errors {
            assert_eq!(e.extensions.as_ref().unwrap().get(MUTATION_APPLIED), Some(&true.into()), "{}", e.message);
        }
        assert_eq!(r.errors[0].code(), Some("data_too_long"), "the code stays");
        assert_eq!(r.errors[1].message, "plain", "only the timeout and limit messages say it");
    }

    #[test]
    fn test_too_large_body() {
        let too_large = |committed| {
            let mut out = b"prefix".to_vec();
            write_too_large(5000, 100, committed, &mut out);
            String::from_utf8(out.split_off(6)).unwrap()
        };
        assert_eq!(
            too_large(false),
            concat!(
                r#"{"data":null,"errors":[{"extensions":{"code":"response_too_large"},"message":"#,
                r#""response too large: 5000 bytes exceeds server.max_response_bytes (100); ask for fewer rows or fields"}]}"#
            )
        );
        let v = parse_json(too_large(true).as_bytes()).unwrap();
        let e = &v.key("errors").as_list().unwrap()[0];
        assert!(e.key("message").as_str().unwrap().ends_with(MUTATION_APPLIED_NOTE));
        assert_eq!(e.key("extensions").key("mutation_applied"), &true.into());
        assert_eq!(e.key("extensions").key("code"), &CODE_RESPONSE_TOO_LARGE.into());
    }

    #[test]
    fn encode_applies_the_byte_limit_to_the_result_alone() {
        let r = Response::from_errors(vec![]);
        for (max, want) in [(None, true), (Some(13), true), (Some(12), false)] {
            let mut out = b"0123456789".to_vec();
            encode(&r, max, false, &mut out);
            assert_eq!(out == br#"0123456789{"data":null}"#, want, "{max:?}");
            assert!(out.starts_with(b"0123456789{\"data\":null"));
        }
    }

    #[test]
    fn a_timeout_is_recognisable_and_tells_about_a_commit() {
        assert_eq!(
            json(&timed_out(false)),
            r#"{"data":null,"errors":[{"message":"context deadline exceeded","locations":[],"extensions":{"code":"timeout"}}]}"#
        );
        assert_eq!(
            json(&timed_out(true)),
            concat!(
                r#"{"data":null,"errors":[{"message":"context deadline exceeded (the mutation itself was applied; do not retry it)","#,
                r#""locations":[],"extensions":{"code":"timeout","mutation_applied":true}}]}"#
            )
        );
    }
}
