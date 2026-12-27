//! Turns tokens into the events of a document: the YAML grammar as a state
//! machine.

use super::SyntaxError;
use super::scanner::{Mark, Scanner, Token, TokenKind};

type Result<T> = std::result::Result<T, SyntaxError>;

/// The anchor and tag in front of a node.
#[derive(Clone, Debug, Default)]
pub(super) struct Properties {
    pub anchor: Option<String>,
    pub tag: String,
}

#[derive(Clone, Debug)]
pub(super) enum EventKind {
    StreamStart,
    StreamEnd,
    DocumentStart,
    DocumentEnd,
    Alias(String),
    Scalar { props: Properties, value: String, plain: bool },
    SequenceStart(Properties),
    SequenceEnd,
    MappingStart(Properties),
    MappingEnd,
}

#[derive(Clone, Debug)]
pub(super) struct Event {
    pub kind: EventKind,
    /// The 1-based line the event starts at.
    pub line: usize,
}

#[derive(Clone, Copy, Debug)]
enum State {
    StreamStart,
    ImplicitDocumentStart,
    DocumentStart,
    DocumentContent,
    DocumentEnd,
    BlockNode,
    BlockSequenceFirstEntry,
    BlockSequenceEntry,
    IndentlessSequenceEntry,
    BlockMappingFirstKey,
    BlockMappingKey,
    BlockMappingValue,
    FlowSequenceFirstEntry,
    FlowSequenceEntry,
    FlowSequenceEntryMappingKey,
    FlowSequenceEntryMappingValue,
    FlowSequenceEntryMappingEnd,
    FlowMappingFirstKey,
    FlowMappingKey,
    FlowMappingValue,
    FlowMappingEmptyValue,
    End,
}

/// Which nodes the grammar allows at a position.
#[derive(Clone, Copy, PartialEq)]
enum Context {
    Flow,
    Block,
    BlockOrIndentlessSequence,
}

pub(super) struct Parser {
    scanner: Scanner,
    state: State,
    /// Where to go on after the current node.
    states: Vec<State>,
    /// The starts of the open collections.
    marks: Vec<Mark>,
    /// Tag handle -> prefix.
    tag_directives: Vec<(String, String)>,
}

/// An error at `context` (the start of the construct), or at `mark` when the
/// construct starts the document.
fn error<T>(context: Mark, problem: &str, mark: Mark) -> Result<T> {
    let line = if context.line != 0 { context.line } else { mark.line };
    Err(SyntaxError { line, problem: problem.to_owned() })
}

fn event(kind: EventKind, mark: Mark) -> Result<Event> {
    Ok(Event { kind, line: mark.line + 1 })
}

/// A node left out: an empty plain scalar.
fn empty_scalar(mark: Mark) -> Result<Event> {
    event(EventKind::Scalar { props: Properties::default(), value: String::new(), plain: true }, mark)
}

impl Parser {
    /// `input` must be decoded (see [`super::reader::decode_input`]).
    pub(super) fn new(input: Vec<u8>) -> Self {
        Parser {
            scanner: Scanner::new(input),
            state: State::StreamStart,
            states: Vec::new(),
            marks: Vec::new(),
            tag_directives: Vec::new(),
        }
    }

    /// The next event; after the end of the stream, its end again.
    pub(super) fn next_event(&mut self) -> Result<Event> {
        match self.state {
            State::StreamStart => {
                let token = self.scanner.take()?;
                self.state = State::ImplicitDocumentStart;
                event(EventKind::StreamStart, token.start)
            }
            State::ImplicitDocumentStart => self.document_start(true),
            State::DocumentStart => self.document_start(false),
            State::DocumentContent => self.document_content(),
            State::DocumentEnd => self.document_end(),
            State::BlockNode => self.node(Context::Block),
            State::BlockSequenceFirstEntry => self.block_sequence_entry(true),
            State::BlockSequenceEntry => self.block_sequence_entry(false),
            State::IndentlessSequenceEntry => self.indentless_sequence_entry(),
            State::BlockMappingFirstKey => self.block_mapping_key(true),
            State::BlockMappingKey => self.block_mapping_key(false),
            State::BlockMappingValue => self.block_mapping_value(),
            State::FlowSequenceFirstEntry => self.flow_sequence_entry(true),
            State::FlowSequenceEntry => self.flow_sequence_entry(false),
            State::FlowSequenceEntryMappingKey => self.flow_sequence_entry_mapping_key(),
            State::FlowSequenceEntryMappingValue => self.flow_sequence_entry_mapping_value(),
            State::FlowSequenceEntryMappingEnd => {
                let (_, mark) = self.peek()?;
                self.state = State::FlowSequenceEntry;
                event(EventKind::MappingEnd, mark)
            }
            State::FlowMappingFirstKey => self.flow_mapping_key(true),
            State::FlowMappingKey => self.flow_mapping_key(false),
            State::FlowMappingValue => self.flow_mapping_value(false),
            State::FlowMappingEmptyValue => self.flow_mapping_value(true),
            State::End => event(EventKind::StreamEnd, Mark::default()),
        }
    }

    fn peek(&mut self) -> Result<(TokenKind, Mark)> {
        self.scanner.peek().map(|t| (t.kind, t.start))
    }

    /// Continues with the state after the finished node.
    fn pop_state(&mut self) {
        self.state = self.states.pop().unwrap_or(State::End);
    }

    /// Opens a collection: takes its start token.
    fn open(&mut self) -> Result<()> {
        let token = self.scanner.take()?;
        self.marks.push(token.start);
        Ok(())
    }

    /// Closes a collection: takes its end token.
    fn close(&mut self, kind: EventKind) -> Result<Event> {
        let token = self.scanner.take()?;
        self.pop_state();
        self.marks.pop();
        event(kind, token.start)
    }

    fn context_mark(&mut self) -> Mark {
        self.marks.pop().unwrap_or_default()
    }

    /// Parses a node and then goes on with `next`.
    fn node_then(&mut self, next: State, context: Context) -> Result<Event> {
        self.states.push(next);
        self.node(context)
    }

    fn empty_then(&mut self, next: State, mark: Mark) -> Result<Event> {
        self.state = next;
        empty_scalar(mark)
    }

    // --- documents ---

    fn document_start(&mut self, implicit: bool) -> Result<Event> {
        use TokenKind::*;
        let (mut kind, mut start) = self.peek()?;
        if !implicit {
            while kind == DocumentEnd {
                self.scanner.take()?;
                (kind, start) = self.peek()?;
            }
        }
        if kind == StreamEnd {
            self.scanner.take()?;
            self.state = State::End;
            return event(EventKind::StreamEnd, start);
        }
        self.process_directives()?;
        if implicit && !matches!(kind, VersionDirective | TagDirective | DocumentStart) {
            self.states.push(State::DocumentEnd);
            self.state = State::BlockNode;
        } else {
            let (kind, mark) = self.peek()?;
            if kind != DocumentStart {
                return error(Mark::default(), "did not find expected <document start>", mark);
            }
            self.scanner.take()?;
            self.states.push(State::DocumentEnd);
            self.state = State::DocumentContent;
        }
        event(EventKind::DocumentStart, start)
    }

    fn document_content(&mut self) -> Result<Event> {
        use TokenKind::*;
        let (kind, mark) = self.peek()?;
        if matches!(kind, VersionDirective | TagDirective | DocumentStart | DocumentEnd | StreamEnd) {
            self.pop_state();
            return empty_scalar(mark);
        }
        self.node(Context::Block)
    }

    fn document_end(&mut self) -> Result<Event> {
        let (kind, mark) = self.peek()?;
        if kind == TokenKind::DocumentEnd {
            self.scanner.take()?;
        }
        self.tag_directives.clear();
        self.state = State::DocumentStart;
        event(EventKind::DocumentEnd, mark)
    }

    fn process_directives(&mut self) -> Result<()> {
        let mut version_seen = false;
        loop {
            let (kind, mark) = self.peek()?;
            match kind {
                TokenKind::VersionDirective => {
                    if version_seen {
                        return error(Mark::default(), "found duplicate %YAML directive", mark);
                    }
                    if self.scanner.take()?.value != "1.1" {
                        return error(Mark::default(), "found incompatible YAML document", mark);
                    }
                    version_seen = true;
                }
                TokenKind::TagDirective => {
                    let Token { value: handle, suffix: prefix, .. } = self.scanner.take()?;
                    if self.tag_directives.iter().any(|(h, _)| *h == handle) {
                        return error(Mark::default(), "found duplicate %TAG directive", mark);
                    }
                    self.tag_directives.push((handle, prefix));
                }
                _ => break,
            }
        }
        for (handle, prefix) in [("!", "!"), ("!!", "tag:yaml.org,2002:")] {
            if !self.tag_directives.iter().any(|(h, _)| h == handle) {
                self.tag_directives.push((handle.into(), prefix.into()));
            }
        }
        Ok(())
    }

    // --- nodes ---

    fn node(&mut self, context: Context) -> Result<Event> {
        use TokenKind::*;
        let (mut kind, start) = self.peek()?;
        if kind == Alias {
            let token = self.scanner.take()?;
            self.pop_state();
            return event(EventKind::Alias(token.value), start);
        }
        let mut anchor = None;
        let mut tag: Option<Token> = None;
        while (kind == Anchor && anchor.is_none()) || (kind == Tag && tag.is_none()) {
            let token = self.scanner.take()?;
            if kind == Anchor {
                anchor = Some(token.value);
            } else {
                tag = Some(token);
            }
            kind = self.peek()?.0;
        }
        let tag = match tag {
            Some(token) => self.resolve_tag(token, start)?,
            None => String::new(),
        };
        let has_props = anchor.is_some() || !tag.is_empty();
        let props = Properties { anchor, tag };
        let block = context != Context::Flow;
        let (state, collection) = match kind {
            BlockEntry if context == Context::BlockOrIndentlessSequence => {
                (State::IndentlessSequenceEntry, EventKind::SequenceStart(props))
            }
            PlainScalar | QuotedScalar => {
                let token = self.scanner.take()?;
                self.pop_state();
                let plain = kind == PlainScalar;
                return event(EventKind::Scalar { props, value: token.value, plain }, start);
            }
            FlowSequenceStart => (State::FlowSequenceFirstEntry, EventKind::SequenceStart(props)),
            FlowMappingStart => (State::FlowMappingFirstKey, EventKind::MappingStart(props)),
            BlockSequenceStart if block => (State::BlockSequenceFirstEntry, EventKind::SequenceStart(props)),
            BlockMappingStart if block => (State::BlockMappingFirstKey, EventKind::MappingStart(props)),
            _ if has_props => {
                self.pop_state();
                return event(EventKind::Scalar { props, value: String::new(), plain: true }, start);
            }
            _ => {
                let mark = self.peek()?.1;
                return error(start, "did not find expected node content", mark);
            }
        };
        self.state = state;
        event(collection, start)
    }

    /// Expands a tag's handle.
    fn resolve_tag(&self, token: Token, start: Mark) -> Result<String> {
        if token.value.is_empty() {
            return Ok(token.suffix);
        }
        match self.tag_directives.iter().find(|(handle, _)| *handle == token.value) {
            Some((_, prefix)) if !(prefix.is_empty() && token.suffix.is_empty()) => {
                Ok(format!("{prefix}{}", token.suffix))
            }
            _ => error(start, "found undefined tag handle", token.start),
        }
    }

    fn block_sequence_entry(&mut self, first: bool) -> Result<Event> {
        use TokenKind::*;
        if first {
            self.open()?;
        }
        let (kind, mark) = self.peek()?;
        match kind {
            BlockEntry => {
                let entry = self.scanner.take()?;
                if matches!(self.peek()?.0, BlockEntry | BlockEnd) {
                    return self.empty_then(State::BlockSequenceEntry, entry.end);
                }
                self.node_then(State::BlockSequenceEntry, Context::Block)
            }
            BlockEnd => self.close(EventKind::SequenceEnd),
            _ => error(self.context_mark(), "did not find expected '-' indicator", mark),
        }
    }

    /// An entry of a sequence at the indentation of its parent mapping.
    fn indentless_sequence_entry(&mut self) -> Result<Event> {
        use TokenKind::*;
        let (kind, mark) = self.peek()?;
        if kind != BlockEntry {
            self.pop_state();
            return event(EventKind::SequenceEnd, mark);
        }
        let entry = self.scanner.take()?;
        if matches!(self.peek()?.0, BlockEntry | Key | Value | BlockEnd) {
            return self.empty_then(State::IndentlessSequenceEntry, entry.end);
        }
        self.node_then(State::IndentlessSequenceEntry, Context::Block)
    }

    fn block_mapping_key(&mut self, first: bool) -> Result<Event> {
        use TokenKind::*;
        if first {
            self.open()?;
        }
        let (kind, mark) = self.peek()?;
        match kind {
            Key => {
                let key = self.scanner.take()?;
                if matches!(self.peek()?.0, Key | Value | BlockEnd) {
                    return self.empty_then(State::BlockMappingValue, key.end);
                }
                self.node_then(State::BlockMappingValue, Context::BlockOrIndentlessSequence)
            }
            BlockEnd => self.close(EventKind::MappingEnd),
            _ => error(self.context_mark(), "did not find expected key", mark),
        }
    }

    fn block_mapping_value(&mut self) -> Result<Event> {
        use TokenKind::*;
        let (kind, mark) = self.peek()?;
        if kind != Value {
            return self.empty_then(State::BlockMappingKey, mark);
        }
        let value = self.scanner.take()?;
        if matches!(self.peek()?.0, Key | Value | BlockEnd) {
            return self.empty_then(State::BlockMappingKey, value.end);
        }
        self.node_then(State::BlockMappingKey, Context::BlockOrIndentlessSequence)
    }

    /// Takes the comma between two entries of a flow collection.
    fn flow_separator(&mut self, first: bool, problem: &str) -> Result<TokenKind> {
        let (kind, mark) = self.peek()?;
        if first {
            return Ok(kind);
        }
        if kind != TokenKind::FlowEntry {
            return error(self.context_mark(), problem, mark);
        }
        self.scanner.take()?;
        Ok(self.peek()?.0)
    }

    fn flow_sequence_entry(&mut self, first: bool) -> Result<Event> {
        use TokenKind::*;
        if first {
            self.open()?;
        }
        if self.peek()?.0 != FlowSequenceEnd {
            match self.flow_separator(first, "did not find expected ',' or ']'")? {
                FlowSequenceEnd => {}
                Key => {
                    // "[a: b]" holds a mapping of one entry.
                    let key = self.scanner.take()?;
                    self.state = State::FlowSequenceEntryMappingKey;
                    return event(EventKind::MappingStart(Properties::default()), key.start);
                }
                _ => return self.node_then(State::FlowSequenceEntry, Context::Flow),
            }
        }
        self.close(EventKind::SequenceEnd)
    }

    fn flow_sequence_entry_mapping_key(&mut self) -> Result<Event> {
        use TokenKind::*;
        if !matches!(self.peek()?.0, Value | FlowEntry | FlowSequenceEnd) {
            return self.node_then(State::FlowSequenceEntryMappingValue, Context::Flow);
        }
        let token = self.scanner.take()?;
        self.empty_then(State::FlowSequenceEntryMappingValue, token.end)
    }

    fn flow_sequence_entry_mapping_value(&mut self) -> Result<Event> {
        use TokenKind::*;
        let (kind, mark) = self.peek()?;
        if kind == Value {
            self.scanner.take()?;
            if !matches!(self.peek()?.0, FlowEntry | FlowSequenceEnd) {
                return self.node_then(State::FlowSequenceEntryMappingEnd, Context::Flow);
            }
        }
        self.empty_then(State::FlowSequenceEntryMappingEnd, mark)
    }

    fn flow_mapping_key(&mut self, first: bool) -> Result<Event> {
        use TokenKind::*;
        if first {
            self.open()?;
        }
        if self.peek()?.0 != FlowMappingEnd {
            match self.flow_separator(first, "did not find expected ',' or '}'")? {
                FlowMappingEnd => {}
                Key => {
                    self.scanner.take()?;
                    let (kind, mark) = self.peek()?;
                    if matches!(kind, Value | FlowEntry | FlowMappingEnd) {
                        return self.empty_then(State::FlowMappingValue, mark);
                    }
                    return self.node_then(State::FlowMappingValue, Context::Flow);
                }
                _ => return self.node_then(State::FlowMappingEmptyValue, Context::Flow),
            }
        }
        self.close(EventKind::MappingEnd)
    }

    fn flow_mapping_value(&mut self, empty: bool) -> Result<Event> {
        use TokenKind::*;
        let (kind, mut mark) = self.peek()?;
        if !empty && kind == Value {
            self.scanner.take()?;
            let next = self.peek()?;
            if !matches!(next.0, FlowEntry | FlowMappingEnd) {
                return self.node_then(State::FlowMappingKey, Context::Flow);
            }
            mark = next.1;
        }
        self.empty_then(State::FlowMappingKey, mark)
    }
}
