//! The lexer: source text to tokens, on demand.

use std::borrow::Cow;

use super::Result;
use crate::error::{GqlError, Location};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Eof,
    Bang,
    Dollar,
    ParenL,
    ParenR,
    Spread,
    Colon,
    Equals,
    At,
    BracketL,
    BracketR,
    BraceL,
    Pipe,
    BraceR,
    Name,
    Int,
    Float,
    String,
    BlockString,
    Amp,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Eof => "EOF",
            Self::Bang => "!",
            Self::Dollar => "$",
            Self::ParenL => "(",
            Self::ParenR => ")",
            Self::Spread => "...",
            Self::Colon => ":",
            Self::Equals => "=",
            Self::At => "@",
            Self::BracketL => "[",
            Self::BracketR => "]",
            Self::BraceL => "{",
            Self::Pipe => "|",
            Self::BraceR => "}",
            Self::Name => "Name",
            Self::Int => "Int",
            Self::Float => "Float",
            Self::String => "String",
            Self::BlockString => "BlockString",
            Self::Amp => "&",
        }
    }
}

/// A place in the source. The line is tracked while lexing, so locations
/// never need a second scan.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Pos {
    /// Byte offset.
    pub at: usize,
    /// 0-based.
    pub line: usize,
    /// Byte offset of the start of the line.
    pub line_start: usize,
}

/// `value` is only set for names, numbers and strings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Token<'a> {
    pub kind: Kind,
    pub start: Pos,
    pub end: Pos,
    pub value: Cow<'a, str>,
}

impl Token<'_> {
    pub fn describe(&self) -> String {
        if self.value.is_empty() {
            return self.kind.as_str().to_owned();
        }
        format!("{} \"{}\"", self.kind.as_str(), self.value)
    }
}

const BOM: &[u8] = "\u{FEFF}".as_bytes();

#[derive(Clone, Copy)]
pub(super) struct Lexer<'a> {
    pub src: &'a str,
}

impl<'a> Lexer<'a> {
    /// The byte at `at`, `None` past the end.
    fn byte(&self, at: usize) -> Option<u8> {
        self.src.as_bytes().get(at).copied()
    }

    /// Moves past a line terminator at `p` (`\r\n` counts as one).
    fn newline(&self, p: &mut Pos) {
        let crlf = self.byte(p.at) == Some(b'\r') && self.byte(p.at + 1) == Some(b'\n');
        p.at += if crlf { 2 } else { 1 };
        p.line += 1;
        p.line_start = p.at;
    }

    /// Skips white space, commas, byte order marks and comments.
    fn skip_ignored(&self, mut p: Pos) -> Pos {
        let bytes = self.src.as_bytes();
        while let Some(b) = self.byte(p.at) {
            match b {
                b' ' | b'\t' | b',' => p.at += 1,
                b'\n' | b'\r' => self.newline(&mut p),
                b'#' => {
                    let rest = &bytes[p.at..];
                    p.at += rest.iter().position(|b| *b < 0x20 && *b != b'\t').unwrap_or(rest.len());
                }
                0xEF if bytes[p.at..].starts_with(BOM) => p.at += BOM.len(),
                _ => break,
            }
        }
        p
    }

    /// The token following `from`. All positions are byte offsets. graphql-go
    /// counts characters between two tokens, which makes it read parts of a
    /// name twice after a byte order mark or a non-ASCII comment; that is not
    /// reproduced (but see [`Self::char_pos`]).
    pub fn read(&self, from: Pos) -> Result<Token<'a>> {
        let start = self.skip_ignored(from);
        let at = start.at;
        let Some(b) = self.byte(at) else {
            return Ok(Token { kind: Kind::Eof, start, end: start, value: Cow::Borrowed("") });
        };
        let kind = match b {
            b'!' => Kind::Bang,
            b'$' => Kind::Dollar,
            b'&' => Kind::Amp,
            b'(' => Kind::ParenL,
            b')' => Kind::ParenR,
            b':' => Kind::Colon,
            b'=' => Kind::Equals,
            b'@' => Kind::At,
            b'[' => Kind::BracketL,
            b']' => Kind::BracketR,
            b'{' => Kind::BraceL,
            b'|' => Kind::Pipe,
            b'}' => Kind::BraceR,
            b'.' if self.src[at..].starts_with("...") => Kind::Spread,
            b'_' | b'a'..=b'z' | b'A'..=b'Z' => {
                let rest = &self.src.as_bytes()[at..];
                let len = rest.iter().position(|b| *b != b'_' && !b.is_ascii_alphanumeric()).unwrap_or(rest.len());
                return Ok(self.token(Kind::Name, start, at + len));
            }
            b'-' | b'0'..=b'9' => return self.read_number(start),
            b'"' if self.src[at..].starts_with("\"\"\"") => return self.read_block_string(start),
            b'"' => return self.read_string(start),
            _ => {
                let c = self.char_at(at);
                let what = match c {
                    Some(c) if c < ' ' => format!("Invalid character {}", char_code(Some(c))),
                    c => format!("Unexpected character {}.", char_code(c)),
                };
                return Err(self.error(self.char_pos(from.at, at), what));
            }
        };
        let len = if kind == Kind::Spread { 3 } else { 1 };
        Ok(Token { kind, start, end: Pos { at: at + len, ..start }, value: Cow::Borrowed("") })
    }

    /// A single-line token whose value is its text.
    fn token(&self, kind: Kind, start: Pos, end: usize) -> Token<'a> {
        Token { kind, start, end: Pos { at: end, ..start }, value: Cow::Borrowed(&self.src[start.at..end]) }
    }

    fn char_at(&self, at: usize) -> Option<char> {
        self.src.get(at..)?.chars().next()
    }

    /// graphql-go reports lexical errors at the start of the scan plus the
    /// number of characters (not bytes) read since.
    fn char_pos(&self, from: usize, to: usize) -> usize {
        from + self.src[from..to].chars().count()
    }

    fn error(&self, at: usize, description: impl AsRef<str>) -> Box<GqlError> {
        Box::new(syntax_error(self.src, at, description.as_ref()))
    }

    /// Int:   `-?(0|[1-9][0-9]*)`
    /// Float: `-?(0|[1-9][0-9]*)(\.[0-9]+)?((E|e)(+|-)?[0-9]+)?`
    fn read_number(&self, start: Pos) -> Result<Token<'a>> {
        let mut at = start.at;
        let mut kind = Kind::Int;
        if self.byte(at) == Some(b'-') {
            at += 1;
        }
        if self.byte(at) == Some(b'0') {
            at += 1;
            if let Some(d @ b'0'..=b'9') = self.byte(at) {
                let code = char_code(Some(d.into()));
                return Err(self.error(at, format!("Invalid number, unexpected digit after 0: {code}.")));
            }
        } else {
            at = self.read_digits(at)?;
        }
        if self.byte(at) == Some(b'.') {
            kind = Kind::Float;
            at = self.read_digits(at + 1)?;
        }
        if let Some(b'e' | b'E') = self.byte(at) {
            kind = Kind::Float;
            at += 1;
            if let Some(b'+' | b'-') = self.byte(at) {
                at += 1;
            }
            at = self.read_digits(at)?;
        }
        Ok(self.token(kind, start, at))
    }

    /// The position after one or more digits.
    fn read_digits(&self, start: usize) -> Result<usize> {
        let mut at = start;
        while self.byte(at).is_some_and(|b| b.is_ascii_digit()) {
            at += 1;
        }
        if at == start {
            let code = char_code(self.char_at(at));
            return Err(self.error(at, format!("Invalid number, expected digit but got: {code}.")));
        }
        Ok(at)
    }

    fn read_string(&self, start: Pos) -> Result<Token<'a>> {
        let content = start.at + 1;
        let (mut at, mut chunk) = (content, content);
        let mut buf = String::new();
        loop {
            match self.byte(at) {
                Some(b'"') => break,
                None | Some(b'\n' | b'\r') => {
                    return Err(self.error(self.char_pos(content, at), "Unterminated string."));
                }
                Some(b) if b < 0x20 && b != b'\t' => {
                    let code = char_code(Some(b.into()));
                    let what = format!("Invalid character within String: {code}.");
                    return Err(self.error(self.char_pos(content, at), what));
                }
                Some(b'\\') => {
                    buf.push_str(&self.src[chunk..at]);
                    at = self.read_escape(content, at + 1, &mut buf)?;
                    chunk = at;
                }
                Some(_) => at += 1,
            }
        }
        let tail = &self.src[chunk..at];
        let value = if chunk == content {
            Cow::Borrowed(tail)
        } else {
            buf.push_str(tail);
            Cow::Owned(buf)
        };
        Ok(Token { kind: Kind::String, start, end: Pos { at: at + 1, ..start }, value })
    }

    /// Reads the escape whose backslash precedes `at`; returns the position
    /// after it.
    fn read_escape(&self, content: usize, at: usize, buf: &mut String) -> Result<usize> {
        let c = match self.char_at(at) {
            Some(c @ ('"' | '/' | '\\')) => c,
            Some('b') => '\u{8}',
            Some('f') => '\u{c}',
            Some('n') => '\n',
            Some('r') => '\r',
            Some('t') => '\t',
            Some('u') => {
                let Some(unit) = self.hex4(at + 1) else {
                    let rest = &self.src.as_bytes()[at + 1..];
                    let shown = lossy(&rest[..rest.len().min(4)]);
                    let what = format!("Invalid character escape sequence: \\u{shown}");
                    return Err(self.error(self.char_pos(content, at), what));
                };
                let next = at + 5;
                // A surrogate pair is one character (graphql-go decodes it
                // to two replacement characters).
                if (0xD800..0xDC00).contains(&unit)
                    && self.src.as_bytes()[next..].starts_with(b"\\u")
                    && let Some(low @ 0xDC00..0xE000) = self.hex4(next + 2)
                {
                    let c = 0x10000 + ((unit - 0xD800) << 10) + (low - 0xDC00);
                    buf.push(char::from_u32(c).unwrap_or(char::REPLACEMENT_CHARACTER));
                    return Ok(next + 6);
                }
                buf.push(char::from_u32(unit).unwrap_or(char::REPLACEMENT_CHARACTER));
                return Ok(next);
            }
            c => {
                let c = c.unwrap_or(char::REPLACEMENT_CHARACTER);
                let what = format!("Invalid character escape sequence: \\\\{c}.");
                return Err(self.error(self.char_pos(content, at), what));
            }
        };
        buf.push(c);
        Ok(at + 1)
    }

    /// The value of the four hexadecimal digits at `at`.
    fn hex4(&self, at: usize) -> Option<u32> {
        let digits = self.src.as_bytes().get(at..at + 4)?;
        digits.iter().try_fold(0, |n, b| Some(n << 4 | char::from(*b).to_digit(16)?))
    }

    /// `"""("?"?(\\"""|\\(?!=""")|[^"\\]))*"""`
    fn read_block_string(&self, start: Pos) -> Result<Token<'a>> {
        let content = start.at + 3;
        let mut p = Pos { at: content, ..start };
        let mut chunk = content;
        let mut raw = Cow::Borrowed("");
        while let Some(b) = self.byte(p.at) {
            match b {
                b'"' if self.src.as_bytes()[p.at..].starts_with(b"\"\"\"") => {
                    raw += &self.src[chunk..p.at];
                    let end = Pos { at: p.at + 3, ..p };
                    let value = Cow::Owned(block_string_value(&raw));
                    return Ok(Token { kind: Kind::BlockString, start, end, value });
                }
                b'\\' if self.src.as_bytes()[p.at..].starts_with(b"\\\"\"\"") => {
                    raw += &self.src[chunk..p.at];
                    raw += "\"\"\"";
                    p.at += 4;
                    chunk = p.at;
                }
                b'\n' | b'\r' => self.newline(&mut p),
                b if b < 0x20 && b != b'\t' => {
                    let code = char_code(Some(b.into()));
                    let what = format!("Invalid character within String: {code}.");
                    return Err(self.error(self.char_pos(content, p.at), what));
                }
                _ => p.at += 1,
            }
        }
        Err(self.error(self.char_pos(content, p.at), "Unterminated string."))
    }
}

/// Splits at `\r\n`, `\n` and `\r`.
fn lines(s: &str) -> impl Iterator<Item = &str> {
    let mut rest = Some(s);
    std::iter::from_fn(move || {
        let s = rest?;
        let Some(i) = s.find(['\n', '\r']) else {
            return rest.take();
        };
        let next = if s[i..].starts_with("\r\n") { i + 2 } else { i + 1 };
        rest = Some(&s[next..]);
        Some(&s[..i])
    })
}

fn indent(line: &str) -> usize {
    line.bytes().take_while(|b| matches!(b, b' ' | b'\t')).count()
}

/// The spec's BlockStringValue(): drops the common indentation and the blank
/// lines around the text. The first line keeps its text as it is (graphql-go
/// cuts the common indentation of the *other* lines off it, losing text).
fn block_string_value(raw: &str) -> String {
    let mut lines: Vec<&str> = lines(raw).collect();
    let common = lines.iter().skip(1).filter(|l| indent(l) < l.len()).map(|l| indent(l)).min().unwrap_or(0);
    for l in lines.iter_mut().skip(1) {
        *l = l.get(common..).unwrap_or(l);
    }
    let blank = |l: &&str| indent(l) == l.len();
    let first = lines.iter().position(|l| !blank(l)).unwrap_or(lines.len());
    let last = lines.iter().rposition(|l| !blank(l)).map_or(first, |i| i + 1);
    lines[first..last].join("\n")
}

/// How a character appears in a lexical error; `None` is the end of the file.
fn char_code(c: Option<char>) -> String {
    match c {
        None => "<EOF>".to_owned(),
        Some(c @ ' '..='~') => format!("\"{c}\""),
        Some(c) => format!("\"\\\\u{:04X}\"", u32::from(c)),
    }
}

/// Bytes cut out of the source: each byte of an incomplete character becomes
/// one replacement character, like in Go's JSON encoding.
fn lossy(bytes: &[u8]) -> String {
    let mut out = String::new();
    for chunk in bytes.utf8_chunks() {
        out.push_str(chunk.valid());
        out.extend(chunk.invalid().iter().map(|_| char::REPLACEMENT_CHARACTER));
    }
    out
}

/// The 1-based line and column (in bytes) of a byte offset.
fn location(src: &str, at: usize) -> Location {
    let bytes = src.as_bytes();
    let (mut line, mut line_start, mut i) = (1, 0, 0);
    while i < at.min(bytes.len()) {
        let len = match bytes[i] {
            b'\r' if bytes.get(i + 1) == Some(&b'\n') => 2,
            b'\r' | b'\n' => 1,
            _ => {
                i += 1;
                continue;
            }
        };
        i += len;
        line += 1;
        line_start = i;
    }
    Location { line, column: u32::try_from((at + 1).saturating_sub(line_start)).unwrap_or(u32::MAX) }
}

/// A line of the source as shown in an error: control characters escaped.
fn push_line(out: &mut String, width: usize, number: u32, line: &str) {
    use std::fmt::Write;
    let _ = write!(out, "{number:>width$}: ");
    for c in line.chars() {
        if c < ' ' {
            let _ = write!(out, "\\u{:04X}", u32::from(c));
        } else {
            out.push(c);
        }
    }
    out.push('\n');
}

pub(super) fn syntax_error(src: &str, at: usize, description: &str) -> GqlError {
    let loc = location(src, at);
    let mut msg = format!("Syntax Error GraphQL request ({}:{}) {description}\n\n", loc.line, loc.column);
    let width = (loc.line + 1).to_string().len();
    let first = loc.line.saturating_sub(2) as usize;
    let mut shown = lines(src).skip(first);
    if loc.line >= 2 {
        push_line(&mut msg, width, loc.line - 1, shown.next().unwrap_or_default());
    }
    push_line(&mut msg, width, loc.line, shown.next().unwrap_or_default());
    msg.extend(std::iter::repeat_n(' ', 1 + width + loc.column as usize));
    msg.push_str("^\n");
    if let Some(next) = shown.next() {
        push_line(&mut msg, width, loc.line + 1, next);
    }
    GqlError::at(msg, vec![loc])
}
