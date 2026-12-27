//! Turns the characters of a YAML stream into tokens.
//!
//! The scanner works on UTF-8 bytes; reading past the end yields NUL, which
//! the reader never lets through as input.

use std::collections::{HashMap, VecDeque};

use super::SyntaxError;

type Result<T> = std::result::Result<T, SyntaxError>;

/// A position. `index` and `column` count characters.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Mark {
    pub index: usize,
    pub line: usize,
    pub column: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TokenKind {
    StreamStart,
    StreamEnd,
    VersionDirective,
    TagDirective,
    DocumentStart,
    DocumentEnd,
    BlockSequenceStart,
    BlockMappingStart,
    BlockEnd,
    FlowSequenceStart,
    FlowSequenceEnd,
    FlowMappingStart,
    FlowMappingEnd,
    BlockEntry,
    FlowEntry,
    Key,
    Value,
    Alias,
    Anchor,
    Tag,
    PlainScalar,
    QuotedScalar,
}

/// A token. `value` holds a scalar's text, an anchor's or alias's name, a tag
/// (directive) handle or a version; `suffix` a tag's suffix or a directive's
/// prefix.
#[derive(Clone, Debug)]
pub(super) struct Token {
    pub kind: TokenKind,
    pub start: Mark,
    pub end: Mark,
    pub value: String,
    pub suffix: String,
}

/// A place where a mapping key without `?` may have started.
#[derive(Clone, Copy, Debug, Default)]
struct SimpleKey {
    possible: bool,
    /// The scanner is in block context at the indentation column: the text
    /// must turn out to be a key.
    required: bool,
    token_number: usize,
    mark: Mark,
}

/// Bounds the nesting of flow collections and of indentation.
const MAX_DEPTH: usize = 10_000;

/// How far a `#` is searched ahead of a token.
const COMMENT_LOOKAHEAD: usize = 512;

pub(super) struct Scanner {
    buf: Vec<u8>,
    pos: usize,
    mark: Mark,
    /// Line breaks since the last non-blank character.
    newlines: usize,
    started: bool,
    flow_level: usize,
    tokens: VecDeque<Token>,
    /// Tokens handed out so far.
    tokens_parsed: usize,
    token_available: bool,
    indents: Vec<isize>,
    indent: isize,
    simple_key_allowed: bool,
    simple_keys: Vec<SimpleKey>,
    /// Token number -> index in `simple_keys` of the possible keys.
    simple_keys_by_token: HashMap<usize, usize>,
}

impl Scanner {
    /// `buf` must be valid UTF-8 (see [`super::reader::decode_input`]).
    pub(super) fn new(buf: Vec<u8>) -> Self {
        Scanner {
            buf,
            pos: 0,
            mark: Mark::default(),
            newlines: 0,
            started: false,
            flow_level: 0,
            tokens: VecDeque::new(),
            tokens_parsed: 0,
            token_available: false,
            indents: Vec::new(),
            indent: -1,
            simple_key_allowed: true,
            simple_keys: vec![SimpleKey::default()],
            simple_keys_by_token: HashMap::new(),
        }
    }

    /// The next token, left in the queue.
    pub(super) fn peek(&mut self) -> Result<&Token> {
        if !self.token_available {
            self.fetch_more_tokens()?;
        }
        self.tokens.front().ok_or_else(no_token)
    }

    /// Takes the next token out of the queue.
    pub(super) fn take(&mut self) -> Result<Token> {
        self.peek()?;
        self.token_available = false;
        self.tokens_parsed += 1;
        self.tokens.pop_front().ok_or_else(no_token)
    }

    // --- characters ---

    fn at(&self, offset: usize) -> u8 {
        self.buf.get(self.pos + offset).copied().unwrap_or(0)
    }

    fn is_blank(&self, offset: usize) -> bool {
        matches!(self.at(offset), b' ' | b'\t')
    }

    fn is_break(&self, offset: usize) -> bool {
        self.break_width(offset) > 0
    }

    /// The bytes of the line break at `offset` (CR LF counts as one), or 0.
    fn break_width(&self, offset: usize) -> usize {
        match (self.at(offset), self.at(offset + 1), self.at(offset + 2)) {
            (b'\r', b'\n', _) => 2,
            (b'\r' | b'\n', _, _) => 1,
            (0xc2, 0x85, _) => 2,           // NEL
            (0xe2, 0x80, 0xa8 | 0xa9) => 3, // LS, PS
            _ => 0,
        }
    }

    fn is_break_or_end(&self, offset: usize) -> bool {
        self.at(offset) == 0 || self.is_break(offset)
    }

    fn is_blank_or_end(&self, offset: usize) -> bool {
        self.is_blank(offset) || self.is_break_or_end(offset)
    }

    /// Whether the next characters are alphanumeric, `_` or `-`.
    fn is_word(&self) -> bool {
        let c = self.at(0);
        c.is_ascii_alphanumeric() || c == b'_' || c == b'-'
    }

    /// Whether the line starts with `---` or `...` as a document indicator.
    fn at_document_indicator(&self) -> bool {
        self.mark.column == 0
            && matches!([self.at(0), self.at(1), self.at(2)], [b'-', b'-', b'-'] | [b'.', b'.', b'.'])
            && self.is_blank_or_end(3)
    }

    fn skip(&mut self) {
        self.read(&mut Vec::new());
    }

    /// Moves past one character and copies it.
    fn read(&mut self, out: &mut Vec<u8>) {
        if !self.is_blank(0) {
            self.newlines = 0;
        }
        let width = match self.at(0) {
            0xc0..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xff => 4,
            _ => 1,
        };
        out.extend_from_slice(self.buf.get(self.pos..self.pos + width).unwrap_or_default());
        self.pos += width;
        self.mark.index += 1;
        self.mark.column += 1;
    }

    fn skip_line(&mut self) {
        self.read_line(&mut Vec::new());
    }

    /// Moves past one line break and copies it, normalized to `\n` (LS and PS
    /// stay).
    fn read_line(&mut self, out: &mut Vec<u8>) {
        let width = self.break_width(0);
        if width == 0 {
            return;
        }
        if width == 3 {
            out.extend_from_slice(self.buf.get(self.pos..self.pos + 3).unwrap_or_default());
        } else {
            out.push(b'\n');
        }
        self.mark.index += if self.at(0) == b'\r' { width } else { 1 };
        self.mark.column = 0;
        self.mark.line += 1;
        self.pos += width;
        self.newlines += 1;
    }

    fn skip_blanks(&mut self) {
        while self.is_blank(0) {
            self.skip();
        }
    }

    fn skip_to_line_end(&mut self) {
        while !self.is_break_or_end(0) {
            self.skip();
        }
    }

    // --- errors ---

    /// An error reported at the start of the construct being scanned, or at
    /// the current line when the construct starts the document.
    fn error<T>(&self, context: Mark, problem: impl Into<String>) -> Result<T> {
        let line = [context.line, self.mark.line].into_iter().find(|l| *l != 0).map_or(0, |l| l + 1);
        Err(SyntaxError { line, problem: problem.into() })
    }

    // --- token queue ---

    /// Fills the queue far enough to know its head. More than two tokens are
    /// kept, so a mistake right behind a token is reported before the parser
    /// looks at the token itself.
    fn fetch_more_tokens(&mut self) -> Result<()> {
        loop {
            if self.tokens.len() > 2 {
                // A potential simple key at the head needs the next token.
                match self.simple_keys_by_token.get(&self.tokens_parsed).copied() {
                    Some(key) if self.simple_key_is_valid(key)? => {}
                    _ => break,
                }
            }
            self.fetch_next_token()?;
        }
        self.token_available = true;
        Ok(())
    }

    fn push_token(&mut self, kind: TokenKind, start: Mark, value: Vec<u8>, suffix: Vec<u8>) {
        self.tokens.push_back(Token {
            kind,
            start,
            end: self.mark,
            value: into_string(value),
            suffix: into_string(suffix),
        });
    }

    /// Inserts an empty token at a queue position (`None` = at the end).
    fn insert_token(&mut self, position: Option<usize>, kind: TokenKind, mark: Mark) {
        let position = position.unwrap_or(self.tokens.len()).min(self.tokens.len());
        let token = Token { kind, start: mark, end: mark, value: String::new(), suffix: String::new() };
        self.tokens.insert(position, token);
    }

    fn fetch_next_token(&mut self) -> Result<()> {
        use TokenKind::*;
        if !self.started {
            self.started = true;
            self.push_token(StreamStart, self.mark, Vec::new(), Vec::new());
            return Ok(());
        }
        let scan_mark = self.mark;
        self.scan_to_next_token();
        self.unroll_indent(self.mark.column as isize, scan_mark);

        let c = self.at(0);
        if c == 0 {
            return self.fetch_stream_end();
        }
        if self.mark.column == 0 && c == b'%' {
            return self.fetch_directive();
        }
        if self.at_document_indicator() {
            return self.fetch_document_indicator(if c == b'-' { DocumentStart } else { DocumentEnd });
        }
        let flow = self.flow_level > 0;
        match c {
            b'[' => self.fetch_flow_start(FlowSequenceStart)?,
            b'{' => self.fetch_flow_start(FlowMappingStart)?,
            b']' => self.fetch_flow_end(FlowSequenceEnd)?,
            b'}' => self.fetch_flow_end(FlowMappingEnd)?,
            b',' => self.fetch_flow_entry()?,
            b'-' if self.is_blank_or_end(1) => return self.fetch_block_entry(),
            b'?' if flow || self.is_blank_or_end(1) => self.fetch_key()?,
            b':' if flow || self.is_blank_or_end(1) => self.fetch_value()?,
            b'*' => self.fetch_anchor(Alias)?,
            b'&' => self.fetch_anchor(Anchor)?,
            b'!' => self.fetch_tag()?,
            b'|' if !flow => self.fetch_block_scalar(true)?,
            b'>' if !flow => self.fetch_block_scalar(false)?,
            b'\'' => self.fetch_flow_scalar(true)?,
            b'"' => self.fetch_flow_scalar(false)?,
            b'\t' | b'#' | b'|' | b'>' | b'%' | b'@' | b'`' => {
                return self.error(self.mark, "found character that cannot start any token");
            }
            _ => self.fetch_plain_scalar()?,
        }
        self.skip_line_comment();
        Ok(())
    }

    // --- simple keys ---

    /// Whether the key is still possible: it must end on its line, within
    /// 1024 characters.
    fn simple_key_is_valid(&mut self, index: usize) -> Result<bool> {
        let mark = self.mark;
        let Some(key) = self.simple_keys.get_mut(index) else { return Ok(false) };
        if !key.possible {
            return Ok(false);
        }
        if key.mark.line < mark.line || key.mark.index + 1024 < mark.index {
            key.possible = false;
            let key = *key;
            if key.required {
                return self.error(key.mark, "could not find expected ':'");
            }
            return Ok(false);
        }
        Ok(true)
    }

    /// Notes that a simple key may start here.
    fn save_simple_key(&mut self) -> Result<()> {
        let required = self.flow_level == 0 && self.indent == self.mark.column as isize;
        if self.simple_key_allowed {
            let token_number = self.tokens_parsed + self.tokens.len();
            self.remove_simple_key()?;
            let index = self.simple_keys.len().saturating_sub(1);
            if let Some(key) = self.simple_keys.last_mut() {
                *key = SimpleKey { possible: true, required, token_number, mark: self.mark };
                self.simple_keys_by_token.insert(token_number, index);
            }
        }
        Ok(())
    }

    /// Drops the potential simple key of the current flow level.
    fn remove_simple_key(&mut self) -> Result<()> {
        let Some(key) = self.simple_keys.last_mut() else { return Ok(()) };
        if key.possible {
            key.possible = false;
            let key = *key;
            if key.required {
                return self.error(key.mark, "could not find expected ':'");
            }
            self.simple_keys_by_token.remove(&key.token_number);
        }
        Ok(())
    }

    // --- indentation ---

    /// Opens a block collection when the column is deeper than the current
    /// indentation; its start token goes to `position`.
    fn roll_indent(&mut self, column: usize, position: Option<usize>, kind: TokenKind, mark: Mark) -> Result<()> {
        let column = column as isize;
        if self.flow_level == 0 && self.indent < column {
            self.indents.push(self.indent);
            self.indent = column;
            if self.indents.len() > MAX_DEPTH {
                let at = self.simple_keys.last().map_or(self.mark, |k| k.mark);
                return self.error(at, format!("exceeded max depth of {MAX_DEPTH}"));
            }
            self.insert_token(position, kind, mark);
        }
        Ok(())
    }

    /// Closes the block collections deeper than `column`.
    fn unroll_indent(&mut self, column: isize, mark: Mark) {
        if self.flow_level > 0 {
            return;
        }
        while self.indent > column {
            self.insert_token(None, TokenKind::BlockEnd, mark);
            self.indent = self.indents.pop().unwrap_or(-1);
        }
    }

    // --- fetchers: one token (and what it implies) into the queue ---

    fn fetch_stream_end(&mut self) -> Result<()> {
        if self.mark.column != 0 {
            self.mark.column = 0;
            self.mark.line += 1;
        }
        self.unroll_indent(-1, self.mark);
        self.remove_simple_key()?;
        self.simple_key_allowed = false;
        self.push_token(TokenKind::StreamEnd, self.mark, Vec::new(), Vec::new());
        Ok(())
    }

    fn fetch_directive(&mut self) -> Result<()> {
        self.unroll_indent(-1, self.mark);
        self.remove_simple_key()?;
        self.simple_key_allowed = false;
        self.scan_directive()
    }

    fn fetch_document_indicator(&mut self, kind: TokenKind) -> Result<()> {
        self.unroll_indent(-1, self.mark);
        self.remove_simple_key()?;
        self.simple_key_allowed = false;
        self.skip_indicator(kind, 3);
        Ok(())
    }

    /// Queues a token of `width` characters that carries no value.
    fn skip_indicator(&mut self, kind: TokenKind, width: usize) {
        let start = self.mark;
        for _ in 0..width {
            self.skip();
        }
        self.push_token(kind, start, Vec::new(), Vec::new());
    }

    fn fetch_flow_start(&mut self, kind: TokenKind) -> Result<()> {
        // '[' and '{' may start a simple key, and one may follow them.
        self.save_simple_key()?;
        let token_number = self.tokens_parsed + self.tokens.len();
        self.simple_keys.push(SimpleKey { possible: false, required: false, token_number, mark: self.mark });
        self.flow_level += 1;
        if self.flow_level > MAX_DEPTH {
            return self.error(self.mark, format!("exceeded max depth of {MAX_DEPTH}"));
        }
        self.simple_key_allowed = true;
        self.skip_indicator(kind, 1);
        Ok(())
    }

    fn fetch_flow_end(&mut self, kind: TokenKind) -> Result<()> {
        self.remove_simple_key()?;
        if self.flow_level > 0 {
            self.flow_level -= 1;
            if let Some(key) = self.simple_keys.pop() {
                self.simple_keys_by_token.remove(&key.token_number);
            }
        }
        self.simple_key_allowed = false;
        self.skip_indicator(kind, 1);
        Ok(())
    }

    fn fetch_flow_entry(&mut self) -> Result<()> {
        self.remove_simple_key()?;
        self.simple_key_allowed = true;
        self.skip_indicator(TokenKind::FlowEntry, 1);
        Ok(())
    }

    fn fetch_block_entry(&mut self) -> Result<()> {
        // In flow context the parser reports the '-': it knows the context.
        if self.flow_level == 0 {
            if !self.simple_key_allowed {
                return self.error(self.mark, "block sequence entries are not allowed in this context");
            }
            self.roll_indent(self.mark.column, None, TokenKind::BlockSequenceStart, self.mark)?;
        }
        self.remove_simple_key()?;
        self.simple_key_allowed = true;
        self.skip_indicator(TokenKind::BlockEntry, 1);
        Ok(())
    }

    fn fetch_key(&mut self) -> Result<()> {
        if self.flow_level == 0 {
            if !self.simple_key_allowed {
                return self.error(self.mark, "mapping keys are not allowed in this context");
            }
            self.roll_indent(self.mark.column, None, TokenKind::BlockMappingStart, self.mark)?;
        }
        self.remove_simple_key()?;
        self.simple_key_allowed = self.flow_level == 0;
        self.skip_indicator(TokenKind::Key, 1);
        Ok(())
    }

    fn fetch_value(&mut self) -> Result<()> {
        let index = self.simple_keys.len().saturating_sub(1);
        if self.simple_key_is_valid(index)? {
            // The text before ':' was a simple key: put KEY (and the start of
            // the mapping) in front of it.
            let key = self.simple_keys.get(index).copied().unwrap_or_default();
            // (At the end when the key has been consumed already, as after "[]".)
            let position = key.token_number.checked_sub(self.tokens_parsed);
            self.insert_token(position, TokenKind::Key, key.mark);
            self.roll_indent(key.mark.column, position, TokenKind::BlockMappingStart, key.mark)?;
            if let Some(key) = self.simple_keys.get_mut(index) {
                key.possible = false;
            }
            self.simple_keys_by_token.remove(&key.token_number);
            self.simple_key_allowed = false;
        } else {
            // The ':' follows a complex key.
            if self.flow_level == 0 {
                if !self.simple_key_allowed {
                    return self.error(self.mark, "mapping values are not allowed in this context");
                }
                self.roll_indent(self.mark.column, None, TokenKind::BlockMappingStart, self.mark)?;
            }
            self.simple_key_allowed = self.flow_level == 0;
        }
        self.skip_indicator(TokenKind::Value, 1);
        Ok(())
    }

    fn fetch_anchor(&mut self, kind: TokenKind) -> Result<()> {
        self.save_simple_key()?;
        self.simple_key_allowed = false;
        let start = self.mark;
        self.skip();
        let name = self.read_word();
        let ends = self.is_blank_or_end(0) || b"?:,]}%@`".contains(&self.at(0));
        if name.is_empty() || !ends {
            return self.error(start, "did not find expected alphabetic or numeric character");
        }
        self.push_token(kind, start, name, Vec::new());
        Ok(())
    }

    fn fetch_tag(&mut self) -> Result<()> {
        self.save_simple_key()?;
        self.simple_key_allowed = false;
        self.scan_tag()
    }

    fn fetch_block_scalar(&mut self, literal: bool) -> Result<()> {
        self.remove_simple_key()?;
        self.simple_key_allowed = true;
        self.scan_block_scalar(literal)
    }

    fn fetch_flow_scalar(&mut self, single: bool) -> Result<()> {
        self.save_simple_key()?;
        self.simple_key_allowed = false;
        self.scan_flow_scalar(single)
    }

    fn fetch_plain_scalar(&mut self) -> Result<()> {
        self.save_simple_key()?;
        self.simple_key_allowed = false;
        self.scan_plain_scalar()
    }

    // --- whitespace and comments ---

    fn scan_to_next_token(&mut self) {
        loop {
            // Tabs are allowed in flow context, and in block context except
            // where indentation counts.
            while self.at(0) == b' ' || ((self.flow_level > 0 || !self.simple_key_allowed) && self.at(0) == b'\t') {
                self.skip();
            }
            if self.at(0) == b'#' {
                self.skip_comments();
            }
            if !self.is_break(0) {
                return;
            }
            self.skip_line();
            if self.flow_level == 0 {
                self.simple_key_allowed = true;
            }
        }
    }

    /// Skips a comment and the comment lines that follow it.
    fn skip_comments(&mut self) {
        let mut peek = 0;
        while peek < COMMENT_LOOKAHEAD {
            if self.at(peek) == b'#' {
                self.skip_comment_at(peek);
                peek = 0;
            } else if !self.is_blank(peek) && !self.is_break(peek) {
                return;
            }
            peek += 1;
        }
    }

    /// Skips a comment that ends the line of the token just read.
    fn skip_line_comment(&mut self) {
        if self.newlines > 0 {
            return;
        }
        let blanks = (0..COMMENT_LOOKAHEAD).take_while(|i| self.is_blank(*i)).count();
        if blanks < COMMENT_LOOKAHEAD && self.at(blanks) == b'#' {
            self.skip_comment_at(blanks);
        }
    }

    /// Moves to the end of the line of the comment `offset` characters ahead.
    fn skip_comment_at(&mut self, offset: usize) {
        let seen = self.mark.index + offset;
        loop {
            if !self.is_break_or_end(0) {
                self.skip();
            } else if self.mark.index >= seen || self.at(0) == 0 {
                return;
            } else {
                self.skip_line();
            }
        }
    }

    // --- directives and tags ---

    fn read_word(&mut self) -> Vec<u8> {
        let mut word = Vec::new();
        while self.is_word() {
            self.read(&mut word);
        }
        word
    }

    fn scan_directive(&mut self) -> Result<()> {
        let start = self.mark;
        self.skip();
        let name = self.read_word();
        if name.is_empty() {
            return self.error(start, "could not find expected directive name");
        }
        if !self.is_blank_or_end(0) {
            return self.error(start, "found unexpected non-alphabetical character");
        }
        match name.as_slice() {
            b"YAML" => {
                self.skip_blanks();
                let major = self.scan_version_number(start)?;
                if self.at(0) != b'.' {
                    return self.error(start, "did not find expected digit or '.' character");
                }
                self.skip();
                let minor = self.scan_version_number(start)?;
                self.push_token(TokenKind::VersionDirective, start, format!("{major}.{minor}").into(), Vec::new());
            }
            b"TAG" => {
                self.skip_blanks();
                let handle = self.scan_tag_handle(true, start)?;
                if !self.is_blank(0) {
                    return self.error(start, "did not find expected whitespace");
                }
                self.skip_blanks();
                let prefix = self.scan_tag_uri(&[], start)?;
                if !self.is_blank_or_end(0) {
                    return self.error(start, "did not find expected whitespace or line break");
                }
                self.push_token(TokenKind::TagDirective, start, handle, prefix);
            }
            _ => return self.error(start, "found unknown directive name"),
        }
        self.skip_blanks();
        if self.at(0) == b'#' {
            self.skip_to_line_end();
        }
        if !self.is_break_or_end(0) {
            return self.error(start, "did not find expected comment or line break");
        }
        self.skip_line();
        Ok(())
    }

    fn scan_version_number(&mut self, start: Mark) -> Result<u8> {
        let (mut value, mut length) = (0, 0);
        while self.at(0).is_ascii_digit() {
            length += 1;
            if length > 2 {
                return self.error(start, "found extremely long version number");
            }
            value = value * 10 + (self.at(0) - b'0');
            self.skip();
        }
        if length == 0 {
            return self.error(start, "did not find expected version number");
        }
        Ok(value)
    }

    fn scan_tag(&mut self) -> Result<()> {
        let start = self.mark;
        let (handle, suffix) = if self.at(1) == b'<' {
            // The canonical form !<tag> keeps an empty handle.
            self.skip();
            self.skip();
            let uri = self.scan_tag_uri(&[], start)?;
            if self.at(0) != b'>' {
                return self.error(start, "did not find the expected '>'");
            }
            self.skip();
            (Vec::new(), uri)
        } else {
            let handle = self.scan_tag_handle(false, start)?;
            if handle.len() > 1 && handle.ends_with(b"!") {
                let suffix = self.scan_tag_uri(&[], start)?;
                (handle, suffix)
            } else {
                // Not a handle after all: the start of a !suffix tag, or the
                // tag "!" alone.
                let suffix = self.scan_tag_uri(&handle, start)?;
                if suffix.is_empty() { (suffix, b"!".to_vec()) } else { (b"!".to_vec(), suffix) }
            }
        };
        if !self.is_blank_or_end(0) {
            return self.error(start, "did not find expected whitespace or line break");
        }
        self.push_token(TokenKind::Tag, start, handle, suffix);
        Ok(())
    }

    fn scan_tag_handle(&mut self, directive: bool, start: Mark) -> Result<Vec<u8>> {
        if self.at(0) != b'!' {
            return self.error(start, "did not find expected '!'");
        }
        let mut handle = Vec::new();
        self.read(&mut handle);
        handle.append(&mut self.read_word());
        if self.at(0) == b'!' {
            self.read(&mut handle);
        } else if directive && handle != b"!" {
            return self.error(start, "did not find expected '!'");
        }
        Ok(handle)
    }

    /// Scans a tag URI that starts with `head` (whose leading '!' is dropped).
    fn scan_tag_uri(&mut self, head: &[u8], start: Mark) -> Result<Vec<u8>> {
        let mut uri = head.get(1..).unwrap_or_default().to_vec();
        let mut found = !head.is_empty();
        while self.is_word() || (self.at(0) != 0 && b";/?:@&=+$,.!~*'()[]%".contains(&self.at(0))) {
            if self.at(0) == b'%' {
                self.scan_uri_escapes(start, &mut uri)?;
            } else {
                self.read(&mut uri);
            }
            found = true;
        }
        if !found {
            return self.error(start, "did not find expected tag URI");
        }
        Ok(uri)
    }

    /// Decodes the %XX escapes of one UTF-8 character.
    fn scan_uri_escapes(&mut self, start: Mark, uri: &mut Vec<u8>) -> Result<()> {
        let mut left = 0;
        loop {
            let (Some(high), Some(low), b'%') = (hex(self.at(1)), hex(self.at(2)), self.at(0)) else {
                return self.error(start, "did not find URI escaped octet");
            };
            let octet = (high << 4 | low) as u8;
            if left == 0 {
                left = match octet {
                    0x00..=0x7f => 1,
                    0xc0..=0xdf => 2,
                    0xe0..=0xef => 3,
                    0xf0..=0xf7 => 4,
                    _ => return self.error(start, "found an incorrect leading UTF-8 octet"),
                };
            } else if octet & 0xc0 != 0x80 {
                return self.error(start, "found an incorrect trailing UTF-8 octet");
            }
            uri.push(octet);
            for _ in 0..3 {
                self.skip();
            }
            left -= 1;
            if left == 0 {
                return Ok(());
            }
        }
    }

    // --- scalars ---

    fn scan_block_scalar(&mut self, literal: bool) -> Result<()> {
        let start = self.mark;
        self.skip();

        // The chomping (+ or -) and indentation (1-9) indicators, in any order.
        let (mut chomping, mut increment) = (None, 0);
        for _ in 0..2 {
            match self.at(0) {
                c @ (b'+' | b'-') if chomping.is_none() => chomping = Some(c),
                b'0' if increment == 0 => return self.error(start, "found an indentation indicator equal to 0"),
                c @ b'1'..=b'9' if increment == 0 => increment = usize::from(c - b'0'),
                _ => break,
            }
            self.skip();
        }
        self.skip_blanks();
        if self.at(0) == b'#' {
            self.skip_to_line_end();
        }
        if !self.is_break_or_end(0) {
            return self.error(start, "did not find expected comment or line break");
        }
        self.skip_line();

        let mut end = self.mark;
        let mut indent = if increment > 0 { self.indent.max(0) as usize + increment } else { 0 };
        let (mut text, mut leading_break, mut trailing_breaks) = (Vec::new(), Vec::new(), Vec::new());
        self.scan_block_scalar_breaks(&mut indent, &mut trailing_breaks, start, &mut end)?;
        let mut leading_blank = false;
        while self.mark.column == indent && self.at(0) != 0 {
            // At the beginning of a non-empty line: fold the line break before
            // it, unless one of the two lines is more indented.
            let blank = self.is_blank(0);
            if !literal && !leading_blank && !blank && leading_break.first() == Some(&b'\n') {
                if trailing_breaks.is_empty() {
                    text.push(b' ');
                }
                leading_break.clear();
            } else {
                text.append(&mut leading_break);
            }
            text.append(&mut trailing_breaks);
            leading_blank = blank;
            while !self.is_break_or_end(0) {
                self.read(&mut text);
            }
            self.read_line(&mut leading_break);
            self.scan_block_scalar_breaks(&mut indent, &mut trailing_breaks, start, &mut end)?;
        }
        if chomping != Some(b'-') {
            text.append(&mut leading_break);
        }
        if chomping == Some(b'+') {
            text.append(&mut trailing_breaks);
        }
        let value = into_string(text);
        self.tokens.push_back(Token { kind: TokenKind::QuotedScalar, start, end, value, suffix: String::new() });
        Ok(())
    }

    /// Eats indentation and empty lines, and determines the indentation of the
    /// scalar when `indent` is 0.
    fn scan_block_scalar_breaks(
        &mut self,
        indent: &mut usize,
        breaks: &mut Vec<u8>,
        start: Mark,
        end: &mut Mark,
    ) -> Result<()> {
        *end = self.mark;
        let mut max_indent = 0;
        loop {
            while (*indent == 0 || self.mark.column < *indent) && self.at(0) == b' ' {
                self.skip();
            }
            max_indent = max_indent.max(self.mark.column);
            if (*indent == 0 || self.mark.column < *indent) && self.at(0) == b'\t' {
                return self.error(start, "found a tab character where an indentation space is expected");
            }
            if !self.is_break(0) {
                break;
            }
            self.read_line(breaks);
            *end = self.mark;
        }
        if *indent == 0 {
            *indent = max_indent.max((self.indent + 1).max(1) as usize);
        }
        Ok(())
    }

    fn scan_flow_scalar(&mut self, single: bool) -> Result<()> {
        let start = self.mark;
        self.skip();
        let close = if single { b'\'' } else { b'"' };
        let mut text = Vec::new();
        loop {
            if self.at_document_indicator() {
                return self.error(start, "found unexpected document indicator");
            }
            if self.at(0) == 0 {
                return self.error(start, "found unexpected end of stream");
            }
            let mut joined = false; // an escaped line break: join without a space
            while !self.is_blank_or_end(0) {
                if single && self.at(0) == b'\'' && self.at(1) == b'\'' {
                    text.push(b'\'');
                    self.skip();
                    self.skip();
                } else if self.at(0) == close {
                    break;
                } else if !single && self.at(0) == b'\\' && self.is_break(1) {
                    self.skip();
                    self.skip_line();
                    joined = true;
                    break;
                } else if !single && self.at(0) == b'\\' {
                    self.scan_escape(start, &mut text)?;
                } else {
                    self.read(&mut text);
                }
            }
            if self.at(0) == close {
                break;
            }
            let space = self.scan_space(joined, None)?;
            space.join(&mut text);
        }
        self.skip();
        self.push_token(TokenKind::QuotedScalar, start, text, Vec::new());
        Ok(())
    }

    /// Decodes a backslash escape of a double-quoted scalar.
    fn scan_escape(&mut self, start: Mark, text: &mut Vec<u8>) -> Result<()> {
        let mut digits = 0;
        let plain = match self.at(1) {
            b'0' => "\0",
            b'a' => "\x07",
            b'b' => "\x08",
            b't' | b'\t' => "\t",
            b'n' => "\n",
            b'v' => "\x0b",
            b'f' => "\x0c",
            b'r' => "\r",
            b'e' => "\x1b",
            b' ' => " ",
            b'"' => "\"",
            b'\'' => "'",
            b'\\' => "\\",
            b'N' => "\u{85}",
            b'_' => "\u{a0}",
            b'L' => "\u{2028}",
            b'P' => "\u{2029}",
            c @ (b'x' | b'u' | b'U') => {
                digits = match c {
                    b'x' => 2,
                    b'u' => 4,
                    _ => 8,
                };
                ""
            }
            _ => return self.error(start, "found unknown escape character"),
        };
        text.extend_from_slice(plain.as_bytes());
        self.skip();
        self.skip();
        if digits == 0 {
            return Ok(());
        }
        let mut code: u32 = 0;
        for i in 0..digits {
            let Some(digit) = hex(self.at(i)) else {
                return self.error(start, "did not find expected hexdecimal number");
            };
            code = code << 4 | digit;
        }
        let Some(c) = char::from_u32(code) else {
            return self.error(start, "found invalid Unicode character escape code");
        };
        text.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
        for _ in 0..digits {
            self.skip();
        }
        Ok(())
    }

    fn scan_plain_scalar(&mut self) -> Result<()> {
        let start = self.mark;
        let mut end = self.mark;
        let indent = (self.indent + 1) as usize;
        let mut text = Vec::new();
        let mut space = Space::default();
        while !self.at_document_indicator() && self.at(0) != b'#' {
            while !self.is_blank_or_end(0) {
                let c = self.at(0);
                if (c == b':' && self.is_blank_or_end(1)) || (self.flow_level > 0 && b",?[]{}".contains(&c)) {
                    break;
                }
                std::mem::take(&mut space).join(&mut text);
                self.read(&mut text);
                end = self.mark;
            }
            if !(self.is_blank(0) || self.is_break(0)) {
                break;
            }
            space = self.scan_space(false, Some((start, indent)))?;
            if self.flow_level == 0 && self.mark.column < indent {
                break;
            }
        }
        // A line break after the text: a simple key may follow.
        if space.broken {
            self.simple_key_allowed = true;
        }
        let value = into_string(text);
        self.tokens.push_back(Token { kind: TokenKind::PlainScalar, start, end, value, suffix: String::new() });
        Ok(())
    }

    /// Consumes the blanks and line breaks between two words of a scalar.
    /// `broken`: a line break came before. `plain` is the start and minimum
    /// indentation of a plain scalar, where tabs may not indent.
    fn scan_space(&mut self, broken: bool, plain: Option<(Mark, usize)>) -> Result<Space> {
        let mut space = Space { broken, ..Space::default() };
        loop {
            if self.is_blank(0) {
                if !space.broken {
                    self.read(&mut space.blanks);
                    continue;
                }
                if let Some((start, indent)) = plain
                    && self.mark.column < indent
                    && self.at(0) == b'\t'
                {
                    return self.error(start, "found a tab character that violates indentation");
                }
                self.skip();
            } else if self.is_break(0) {
                if space.broken {
                    self.read_line(&mut space.trailing_breaks);
                } else {
                    space.blanks.clear();
                    self.read_line(&mut space.leading_break);
                    space.broken = true;
                }
            } else {
                return Ok(space);
            }
        }
    }
}

/// The white space between two words of a flow scalar.
#[derive(Default)]
struct Space {
    blanks: Vec<u8>,
    broken: bool,
    leading_break: Vec<u8>,
    trailing_breaks: Vec<u8>,
}

impl Space {
    /// Appends the space with its line breaks folded: a single one becomes a
    /// space, of several the first disappears.
    fn join(mut self, text: &mut Vec<u8>) {
        if !self.broken {
            text.append(&mut self.blanks);
        } else if self.leading_break.first() == Some(&b'\n') && self.trailing_breaks.is_empty() {
            text.push(b' ');
        } else {
            if self.leading_break.first() != Some(&b'\n') {
                text.append(&mut self.leading_break);
            }
            text.append(&mut self.trailing_breaks);
        }
    }
}

fn hex(c: u8) -> Option<u32> {
    char::from(c).to_digit(16)
}

/// Token texts are valid UTF-8 except for tags with bad %XX escapes.
fn into_string(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

fn no_token() -> SyntaxError {
    SyntaxError { line: 0, problem: "unknown problem parsing YAML content".into() }
}
