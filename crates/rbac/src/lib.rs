//! Resolves the role rules from the YAML config against the introspected
//! catalog, and evaluates row-level filters / column presets at request time
//! by binding JWT claims as SQL parameters.
//!
//! Nothing here ever interpolates a claim value into SQL text: claim values
//! always travel as statement parameters.
//!
//! Errors are complete user-facing messages.

#![forbid(unsafe_code)]

mod access;
mod claims;
mod filter;

pub use access::{Access, ArgPreset, NativeAccess, OpAccess, Preset, TableAccess, resolve, resolve_native};
pub use claims::{Identity, lookup_claim};
pub use filter::Filter;

#[cfg(test)]
mod tests;
