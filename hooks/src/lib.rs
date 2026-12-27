//! YOUR extension point: drop `.rs` files into `hooks/src/` and they are
//! compiled into the gqlgate binary on the next build (`docker compose up
//! --build`; no other wiring needed).
//!
//! Every file has a `register` function that registers its code:
//!
//! ```ignore
//! use gqlgate::prelude::*;
//!
//! pub fn register(r: &mut Registry) { /* r.mutation_hook(..) ... */ }
//! ```
//!
//!   - `r.mutation_hook("name", hook_fn(..))`: lifecycle hooks, referenced
//!     from the YAML hooks: section by name; they run inside the mutation's
//!     transaction (return an error to roll it back).
//!   - `r.custom_field(..)`: extra root queries/mutations (e.g. signup),
//!     mounted automatically for their allowed_roles.
//!   - `r.object_field(..)`: computed fields on generated table types (e.g.
//!     users.avatar_url), mounted for the roles that can read the columns
//!     they require; see avatar.rs.sample.
//!   - `r.role_resolver(..)`: fully custom token -> role mapping.
//!
//! Files here may use ANY crate (HTTP clients, uuid, ...): add it to
//! hooks/Cargo.toml. See signup.rs.sample and avatar.rs.sample for complete
//! examples (rename one to .rs to activate).

#![forbid(unsafe_code)]

include!(concat!(env!("OUT_DIR"), "/hooks.rs"));
