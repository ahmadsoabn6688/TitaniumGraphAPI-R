//! One running operation of a WebSocket connection: once for a query or
//! mutation, on an interval for a subscription.

use std::sync::Arc;

use gqlgate_graphql::ast::OperationType;
use gqlgate_graphql::{GqlError, Map};
use gqlgate_rbac::Identity;
use hyper::StatusCode;
use sha2::{Digest, Sha256};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use super::conn::{Authorized, Conn, Ops};
use super::prepare::{Prepared, prepare};
use super::protocol;
use crate::State;
use crate::http::status_code;
use crate::request::GraphqlRequest;
use crate::respond::{self, Operation, query_timeout};

/// The largest result buffer a subscription keeps from one poll to the next.
const KEPT_BUFFER: usize = 16 << 10;

/// How a connection reaches one of its operations.
pub(crate) struct OpHandle {
    serial: u64,
    /// Stops the operation, a running execution included. A message being
    /// written is completed first.
    pub cancel: CancellationToken,
    /// Cancelled when the operation's task is over.
    pub ended: CancellationToken,
}

pub(crate) struct Op {
    conn: Arc<Conn>,
    id: Arc<str>,
    serial: u64,
    caller: Arc<str>,
    request: GraphqlRequest,
    cancel: CancellationToken,
    ended: CancellationToken,
}

impl Drop for Op {
    fn drop(&mut self) {
        self.conn.ops.lock().running -= 1;
        self.conn.server.hub.release_op(&self.caller);
        self.ended.cancel();
    }
}

/// The operation was completed by the client, or the connection is closing.
struct Cancelled;

impl Op {
    /// Registers an operation whose place in the limits is reserved.
    pub fn start(conn: Arc<Conn>, ops: &mut Ops, caller: Arc<str>, id: Arc<str>, request: GraphqlRequest) -> Self {
        let serial = ops.next_serial;
        ops.next_serial += 1;
        ops.running += 1;
        let (cancel, ended) = (conn.closing.child_token(), CancellationToken::new());
        ops.by_id.insert(id.clone(), OpHandle { serial, cancel: cancel.clone(), ended: ended.clone() });
        Self { conn, id, serial, caller, request, cancel, ended }
    }

    pub async fn run(self) {
        let _ = self.steps().await;
        self.forget();
    }

    /// Runs one step that may be abandoned at any await.
    async fn step<T>(&self, f: impl Future<Output = T>) -> Result<T, Cancelled> {
        self.cancel.run_until_cancelled(f).await.ok_or(Cancelled)
    }

    async fn steps(&self) -> Result<(), Cancelled> {
        let (st, id) = match self.step(self.conn.authorize()).await? {
            Authorized::Yes(st, id) => (st, id),
            Authorized::Closed => return Ok(()),
            Authorized::Retry => {
                let e = "the connection could not be re-authenticated just now (role lookup busy or slow); try again";
                return self.fail(vec![busy(e)]).await;
            }
        };
        let prepared = match self.prepare(&st, &id) {
            Ok(p) => p,
            Err(errors) => return self.fail(errors).await,
        };
        if prepared.op_type == OperationType::Subscription {
            return self.poll(prepared, id).await;
        }
        let mut message = protocol::begin(&self.id, "next");
        if !self.step(self.execute(&prepared, &id, &mut message)).await? {
            let e = format!(
                "server busy: no free execution slot within {} (server.subscriptions.max_concurrent_polls); try again",
                gqlgate_config::format_duration(query_timeout(&prepared.st))
            );
            return self.fail(vec![busy(e)]).await;
        }
        message.extend_from_slice(protocol::END);
        self.end([message, protocol::complete_message(&self.id)]).await
    }

    fn prepare(&self, st: &Arc<State>, id: &Identity) -> Result<Prepared, Vec<GqlError>> {
        prepare(st, &id.role, &self.request.query, &self.request.operation_name)
    }

    /// Runs a subscription again and again, sending the result whenever it
    /// has changed.
    async fn poll(&self, mut p: Prepared, mut id: Arc<Identity>) -> Result<(), Cancelled> {
        let begin = protocol::begin(&self.id, "next");
        let mut message = begin.clone();
        let mut last: Option<[u8; 32]> = None;
        loop {
            // Without a slot in time this poll is skipped.
            if self.step(self.execute(&p, &id, &mut message)).await? {
                let sum: [u8; 32] = Sha256::digest(&message[begin.len()..]).into();
                if last != Some(sum) {
                    last = Some(sum);
                    let mut message = std::mem::replace(&mut message, begin.clone());
                    message.extend_from_slice(protocol::END);
                    if self.cancel.is_cancelled() || !self.conn.send(message).await {
                        return Ok(());
                    }
                }
            }
            // Many subscriptions sit idle between polls: do not let each hold
            // on to a large buffer.
            if message.capacity() > KEPT_BUFFER {
                message = begin.clone();
            }
            message.truncate(begin.len());

            let st = loop {
                self.step(sleep(p.interval)).await?;
                match self.step(self.conn.authorize()).await? {
                    Authorized::Yes(st, now) => {
                        id = now;
                        break st;
                    }
                    Authorized::Closed => return Ok(()),
                    // Nothing runs on an unconfirmed identity; try again
                    // later.
                    Authorized::Retry => {}
                }
            };
            if !Arc::ptr_eq(&st, &p.st) {
                // A reload swapped the serving state: re-validate against
                // the role's new schema (and pick up its new interval).
                p = match self.prepare(&st, &id) {
                    Ok(p) => p,
                    Err(errors) => return self.fail(errors).await,
                };
            }
        }
    }

    /// Runs the operation once and appends its result; false when no
    /// max_concurrent_polls slot was free within the query timeout.
    async fn execute(&self, p: &Prepared, id: &Arc<Identity>, out: &mut Vec<u8>) -> bool {
        let Some(role) = p.schema() else { return false };
        // A query may run its root fields in parallel, each on its own
        // pooled connection: it takes one slot per root field, up to
        // max_parallel_root_fields.
        let parallel = usize::try_from(p.st.cfg.server.max_parallel_root_fields).unwrap_or(1);
        let weight = if p.op_type == OperationType::Query { p.roots.min(parallel).max(1) } else { 1 };
        let Ok(_slots) = timeout(query_timeout(&p.st), self.conn.server.hub.polls.acquire(weight)).await else {
            return false;
        };
        let op = Operation {
            st: &p.st,
            role,
            id,
            document: p.document.clone(),
            name: &self.request.operation_name,
            variables: Map::clone(&self.request.variables),
        };
        respond::run(op, &self.conn.server.ext, out).await;
        true
    }

    async fn fail(&self, errors: Vec<GqlError>) -> Result<(), Cancelled> {
        self.end([protocol::error_message(&self.id, &errors)]).await
    }

    /// Ends the operation on the server side: unless the client completed it
    /// already, it is forgotten (its id free again) and its final messages
    /// are sent.
    async fn end<const N: usize>(&self, messages: [Vec<u8>; N]) -> Result<(), Cancelled> {
        if self.cancel.is_cancelled() {
            return Err(Cancelled);
        }
        self.forget();
        for m in messages {
            if !self.conn.send(m).await {
                break;
            }
        }
        Ok(())
    }

    fn forget(&self) {
        let mut ops = self.conn.ops.lock();
        if ops.by_id.get(&self.id).is_some_and(|op| op.serial == self.serial) {
            ops.by_id.remove(&self.id);
        }
    }
}

/// An operation refused for lack of capacity: what HTTP answers with 503.
fn busy(message: impl Into<String>) -> GqlError {
    GqlError::new(message).or_code(&status_code(StatusCode::SERVICE_UNAVAILABLE))
}
