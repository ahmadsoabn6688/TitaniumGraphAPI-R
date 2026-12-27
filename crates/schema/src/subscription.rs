//! Subscriptions (live queries).
//!
//! A role's Subscription root mirrors the read root fields of every table and
//! native query it may subscribe to (select.subscribe: true): `<t>_by_pk`,
//! `<t>_connection`, `<t>_aggregate`, the unique-key lookups `<t>_by_<cols>`
//! and, for tables without a usable key, `<t>_list`; for native queries `<q>`
//! and `<q>_connection`. Each one is the query field itself (same arguments,
//! same resolver, same RBAC), so a subscription can never read more than the
//! matching query. The transport re-executes the operation on an interval
//! with a fresh request context per tick, and pushes a result only when it
//! differs from the last one sent.
//!
//! `subscribe` gates the root fields only: relationships selected below them
//! follow the related table's select permission, as in queries.

use std::sync::Arc;
use std::time::Duration;

use gqlgate_config::{self as config, SUBSCRIPTION_UNIQUE, SubscriptionPolling, format_duration};
use gqlgate_graphql::Fields;

use crate::builder::{PollIntervals, unique_lookups};
use crate::runtime::{RoleView, TableInfo};

/// The role's Subscription root fields, copied from `query` (after the root
/// docs were applied, before custom fields can replace a generated one), and
/// each field's polling interval.
pub(crate) fn subscription_fields(rv: &RoleView, query: &Fields) -> (Fields, PollIntervals) {
    let (mut fields, mut intervals) = (Fields::new(), PollIntervals::new());
    let cfg = &rv.shared.cfg;
    let subs = &cfg.server.subscriptions;
    if !subs.on() {
        return (fields, intervals);
    }
    let mut add = |name: &Arc<str>, kind: &str, polling: Option<&SubscriptionPolling>| {
        let Some(f) = query.get(name) else { return };
        let every = SubscriptionPolling::interval_or(polling, kind, subs.poll_interval());
        let mut live = f.clone();
        live.description = Some(live_description(f.description.as_deref().unwrap_or_default(), every));
        fields.insert(name.clone(), live);
        intervals.insert(name.clone(), every);
    };
    let subscribable = |ti: &TableInfo| ti.access.select.as_ref().is_some_and(|s| s.subscribe);

    for ti in rv.tables_in_order().filter(|ti| subscribable(ti)) {
        let tn = &ti.table.name;
        let polling = cfg.tables.get(&**tn).and_then(Option::as_ref).and_then(|t| t.subscriptions.as_ref());
        let mut add_root = |kind: &str| add(&ti.model.root_name(kind), kind, polling);
        add_root(config::ROOT_AGGREGATE);
        if ti.read_key_exposable() {
            add_root(config::ROOT_BY_PK);
            add_root(config::ROOT_CONNECTION);
        } else if let Some(list) = rv.shared.names.list_name(tn) {
            add(list, config::ROOT_LIST, polling);
        }
        for name in unique_lookups(rv, ti).filter_map(|(_, names)| names.query.as_ref()) {
            add(name, SUBSCRIPTION_UNIQUE, polling);
        }
    }
    for ni in rv.natives_in_order().filter(|ni| subscribable(&ni.ti)) {
        let nm = &ni.model;
        let polling =
            cfg.native_queries.get(&*nm.name).and_then(Option::as_ref).and_then(|q| q.subscriptions.as_ref());
        add(&nm.list.name, config::ROOT_LIST, polling);
        // Without a (readable) key there is no such query field.
        add(&nm.conn.name, config::ROOT_CONNECTION, polling);
    }
    (fields, intervals)
}

/// Documents a subscription field: its query description plus how it is
/// polled.
fn live_description(desc: &str, every: Duration) -> String {
    let live = format!("Live query: re-run every {}, pushed when the result changes.", format_duration(every));
    if desc.is_empty() { live } else { format!("{desc}\n\n{live}") }
}
