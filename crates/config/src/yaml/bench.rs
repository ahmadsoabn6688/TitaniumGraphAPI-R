//! Entry points for `bench/` only (feature `bench-internals`): the reader on
//! its own, without the config decoding around it, so it can be timed and
//! run against the YAML test suite. Not an API: nothing in the gateway uses
//! it and it may change at any time.

use super::node::Document;
use super::parser::{EventKind, Parser};
use super::reader::decode_input;

/// Builds the node tree of the first document, as `Config::parse` does
/// (and yaml.v3's `Unmarshal`, which ignores what follows it). `Ok(None)`:
/// the input holds no document; otherwise the root's number of children.
pub fn parse_first_document(raw: &[u8]) -> Result<Option<usize>, String> {
    let doc = Document::parse(raw).map_err(|e| e.to_string())?;
    Ok(doc.map(|doc| doc.node(doc.root()).children.len()))
}

/// Runs the scanner and parser over every document of the stream, as
/// yaml.v3's `Decoder` would; returns the number of events.
pub fn parse_all_events(raw: &[u8]) -> Result<usize, String> {
    let mut parser = Parser::new(decode_input(raw).map_err(|e| e.to_string())?);
    let mut events = 0;
    loop {
        let event = parser.next_event().map_err(|e| e.to_string())?;
        events += 1;
        if matches!(event.kind, EventKind::StreamEnd) {
            return Ok(events);
        }
    }
}
