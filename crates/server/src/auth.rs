//! The one place that talks to the verifier.

use std::borrow::Cow;
use std::time::{Duration, SystemTime};

use gqlgate_rbac::Identity;
use hyper::StatusCode;
use hyper::header::HeaderMap;

use crate::State;

/// Why a caller was not accepted.
#[derive(Debug)]
pub(crate) struct Denied {
    pub status: StatusCode,
    pub message: String,
    pub expired: bool,
}

/// Authenticates the caller of an HTTP request.
pub(crate) async fn identify(st: &State, headers: &HeaderMap) -> Result<Identity, Denied> {
    identify_with(st, |name| headers.get(name).map(|v| String::from_utf8_lossy(v.as_bytes()))).await
}

/// Authenticates a caller from a header lookup.
pub(crate) async fn identify_with<'a>(
    st: &State,
    header: impl Fn(&str) -> Option<Cow<'a, str>>,
) -> Result<Identity, Denied> {
    let authorization = header("authorization");
    let role = header(st.verifier.role_header());
    st.verifier.identify(authorization.as_deref(), role.as_deref()).await.map_err(|e| Denied {
        status: StatusCode::from_u16(e.status).unwrap_or(StatusCode::UNAUTHORIZED),
        expired: e.expired,
        message: e.message,
    })
}

/// How long the identity's token is still accepted: until its exp claim plus
/// the configured leeway. `None` for an identity without a token.
pub(crate) fn remaining(st: &State, id: &Identity) -> Option<Duration> {
    let deadline = st.verifier.deadline(id)?;
    Some(deadline.duration_since(SystemTime::now()).unwrap_or_default())
}
