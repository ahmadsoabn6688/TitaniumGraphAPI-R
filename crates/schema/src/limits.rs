//! Per-request response accounting. server.max_response_rows bounds how many
//! rows one GraphQL request may read for its response: aliases and nested
//! relationships multiply rows, and every list is only clamped on its own.
//! The budget is shared by every read path that returns rows to the client,
//! and the request fails with `response_too_large` once it is exceeded.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};

use gqlgate_graphql::{ExecContext, FieldError};

use crate::errors::response_too_large;

/// Installed per request (`ExecContext::builder().data(..)`) by the server.
#[derive(Debug, Default)]
pub struct ResponseTracker {
    max_rows: u64,
    rows: AtomicU64,
    exceeded: AtomicBool,
    committed: AtomicBool,
    /// COMMITs that were sent and not (or never) answered.
    unresolved: AtomicU32,
}

impl ResponseTracker {
    /// `max_rows` 0 = unlimited.
    pub fn new(max_rows: u64) -> Self {
        Self { max_rows, ..Default::default() }
    }
    /// Whether the request ran over its row budget.
    pub fn exceeded(&self) -> bool {
        self.exceeded.load(Relaxed)
    }
    /// Whether a mutation of the request committed (so a response-limit
    /// failure must not hide that the write happened).
    pub fn committed(&self) -> bool {
        self.committed.load(Relaxed)
    }
    /// Whether a COMMIT was sent whose outcome is not known (yet): the
    /// connection broke, or the request ran out of time before the answer. A
    /// failure reported now must not read as "nothing was written".
    pub fn commit_unresolved(&self) -> bool {
        self.unresolved.load(Relaxed) > 0
    }
}

/// Records that a mutation committed.
pub(crate) fn note_commit(ctx: &ExecContext) {
    if let Some(t) = ctx.data::<ResponseTracker>() {
        t.committed.store(true, Relaxed);
    }
}

/// Records that a COMMIT is about to be sent.
pub(crate) fn commit_sent(ctx: &ExecContext) {
    if let Some(t) = ctx.data::<ResponseTracker>() {
        t.unresolved.fetch_add(1, Relaxed);
    }
}

/// Records that the database answered a COMMIT, one way or the other.
pub(crate) fn commit_answered(ctx: &ExecContext) {
    if let Some(t) = ctx.data::<ResponseTracker>() {
        t.unresolved.fetch_sub(1, Relaxed);
    }
}

/// Charges `n` rows against the request's budget; fails once it is exceeded
/// (and for every later read).
pub(crate) fn count_rows(ctx: &ExecContext, n: usize) -> Result<(), FieldError> {
    let Some(t) = ctx.data::<ResponseTracker>().filter(|t| t.max_rows > 0) else {
        return Ok(());
    };
    if t.rows.fetch_add(n as u64, Relaxed) + n as u64 > t.max_rows || t.exceeded() {
        t.exceeded.store(true, Relaxed);
        return Err(response_too_large(t.max_rows));
    }
    Ok(())
}
