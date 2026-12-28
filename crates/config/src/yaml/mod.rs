//! A YAML reader with the exact behaviour of gopkg.in/yaml.v3, the library
//! that defined which configs are valid and how a mistake is reported (line,
//! key and type).
//!
//! The scanner and parser follow yaml.v3's (a port of libyaml, MIT, see
//! NOTICE) minus comment retention. They produce a node tree ([`node`]), which
//! [`decode`] turns into the config structs with yaml.v3's typing rules:
//! merge keys, YAML 1.1 booleans for bool fields, strict known fields, and
//! every type error of the document in one message.

mod decode;
mod node;
mod parser;
mod reader;
mod resolve;
mod scanner;

#[cfg(feature = "bench-internals")]
pub mod bench; // re-exported by lib.rs as `bench_internals`

pub(crate) use decode::{
    Decoder, Fatal, Fields, Target, decode_known_fields, yaml_fields, yaml_shorthand, yaml_struct,
};
pub(crate) use node::{NodeId, NodeKind};

#[cfg(test)]
pub(crate) use node::Document;

/// A syntax error: the problem and the line it is reported at (0 = unknown).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SyntaxError {
    pub line: usize,
    pub problem: String,
}

impl std::fmt::Display for SyntaxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("yaml: ")?;
        if self.line != 0 {
            write!(f, "line {}: ", self.line)?;
        }
        f.write_str(&self.problem)
    }
}
