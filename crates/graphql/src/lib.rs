//! The GraphQL engine of GQL Gate: language, type system, validation,
//! introspection and a breadth-first batching executor.
//!
//! The parser, validation rules, value coercion and introspection follow
//! graphql-go v0.8.1 (MIT, see NOTICE), the engine of the Go gateway, down
//! to the error messages, so clients see the same responses.

pub mod ast;
pub mod error;
pub mod exec;
pub mod fast;
pub mod gofmt;
pub mod types;
pub mod value;
pub mod values;

mod introspection;

pub mod parser;
pub mod scalars;
pub mod schema;
pub mod validation;

pub use error::{
    CODE_INTERNAL_ERROR, CODE_PARSE_FAILED, CODE_VALIDATION_FAILED, FieldError, GqlError, Location, PathSegment,
};
pub use exec::{
    ExecContext, ExecParams, FieldResult, ResolveInfo, ResolveParams, Resolved, Resolver, Response, execute,
};
pub use parser::parse;
pub use schema::{DirectiveDef, DirectiveLocation, Schema};
pub use types::*;
pub use validation::validate;
pub use value::{Map, Row, RowShape, Value};

#[cfg(test)]
mod testutil;
