//! The node tree of a document.

use std::collections::HashMap;

use super::SyntaxError;
use super::parser::{EventKind, Parser, Properties};
use super::reader::decode_input;
use super::resolve::{MAP_TAG, MERGE_TAG, SEQ_TAG, STR_TAG, resolve, short_tag};

/// An index into [`Document`].
pub(crate) type NodeId = usize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NodeKind {
    Scalar,
    Sequence,
    Mapping,
    Alias,
}

#[derive(Clone, Debug)]
pub(crate) struct Node {
    pub kind: NodeKind,
    /// The short tag (`!!str`), explicit or resolved from the value.
    pub tag: String,
    /// A scalar's text or an alias's name.
    pub value: String,
    /// The 1-based line the node starts at.
    pub line: usize,
    /// Items, or keys and values in turn. An alias holds its target.
    pub children: Vec<NodeId>,
}

/// One document. Nodes live in one list, so an alias is just an index and a
/// deeply nested document needs no recursion.
#[derive(Debug, Default)]
pub(crate) struct Document {
    nodes: Vec<Node>,
    root: NodeId,
}

impl Document {
    /// Parses the first document of the input; `None` when there is none.
    pub(crate) fn parse(raw: &[u8]) -> Result<Option<Document>, SyntaxError> {
        let mut parser = Parser::new(decode_input(raw)?);
        let mut doc = Document::default();
        let mut anchors: HashMap<String, NodeId> = HashMap::new();
        let mut open: Vec<NodeId> = Vec::new();
        loop {
            let event = parser.next_event()?;
            let (kind, props, default_tag, value) = match event.kind {
                EventKind::StreamStart | EventKind::DocumentStart => continue,
                EventKind::StreamEnd => return Ok(None),
                EventKind::DocumentEnd => return Ok(Some(doc)),
                EventKind::SequenceEnd | EventKind::MappingEnd => {
                    open.pop();
                    continue;
                }
                EventKind::Alias(name) => (NodeKind::Alias, Properties::default(), "", name),
                EventKind::Scalar { props, value, plain } => {
                    let default_tag = match (plain, value.as_str()) {
                        (false, _) => STR_TAG,
                        (true, "<<") => MERGE_TAG,
                        (true, _) => "",
                    };
                    (NodeKind::Scalar, props, default_tag, value)
                }
                EventKind::SequenceStart(props) => (NodeKind::Sequence, props, SEQ_TAG, String::new()),
                EventKind::MappingStart(props) => (NodeKind::Mapping, props, MAP_TAG, String::new()),
            };
            let mut children = Vec::new();
            if kind == NodeKind::Alias {
                let Some(target) = anchors.get(&value) else {
                    let problem = format!("unknown anchor '{value}' referenced");
                    return Err(SyntaxError { line: 0, problem });
                };
                children.push(*target);
            }
            let tag = if !props.tag.is_empty() && props.tag != "!" {
                short_tag(&props.tag).into_owned()
            } else if !default_tag.is_empty() || kind == NodeKind::Alias {
                default_tag.to_owned()
            } else {
                resolve("", &value).map(|(tag, _)| tag).unwrap_or_default()
            };
            let id = doc.nodes.len();
            doc.nodes.push(Node { kind, tag, value, line: event.line, children });
            if let Some(anchor) = props.anchor {
                anchors.insert(anchor, id);
            }
            if let Some(parent) = open.last().and_then(|p| doc.nodes.get_mut(*p)) {
                parent.children.push(id);
            }
            if matches!(kind, NodeKind::Sequence | NodeKind::Mapping) {
                open.push(id);
            }
        }
    }

    pub(crate) fn root(&self) -> NodeId {
        self.root
    }

    pub(crate) fn node(&self, id: NodeId) -> &Node {
        &self.nodes[id] // ids only come from this document
    }
}
