//! The parser: a query document to its AST, with graphql-go's grammar and
//! syntax error messages.

mod lexer;
mod sdl;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use self::lexer::{Kind, Lexer, Pos, Token, syntax_error};
use crate::ast::*;
use crate::error::{CODE_PARSE_FAILED, GqlError};

/// How deeply selection sets, lists, objects and types may be nested. The
/// parser, and everything that walks its result, recurses once per level, so
/// this is what keeps a hostile document from overflowing the stack.
pub const MAX_DEPTH: usize = 500;

/// The error is boxed to keep the stack frames of the recursion small.
type Result<T> = std::result::Result<T, Box<GqlError>>;

/// Parses a document. Type system definitions are accepted, but only kept as
/// [`Definition::TypeSystem`].
pub fn parse(source: &str) -> std::result::Result<Document, GqlError> {
    if u32::try_from(source.len()).is_err() {
        return Err(GqlError::new("The GraphQL document is too large.").or_code(CODE_PARSE_FAILED));
    }
    parse_document(source).map_err(|e| e.or_code(CODE_PARSE_FAILED))
}

fn parse_document(source: &str) -> Result<Document> {
    let lexer = Lexer { src: source };
    let token = lexer.read(Pos::default())?;
    let mut p = Parser { lexer, token, prev_end: 0, depth: 0 };
    let mut definitions = Vec::new();
    while p.token.kind != Kind::Eof {
        definitions.push(p.definition()?);
    }
    Ok(Document { definitions })
}

struct Parser<'a> {
    lexer: Lexer<'a>,
    token: Token<'a>,
    /// Where the last consumed token ended.
    prev_end: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    // Helpers.

    /// Moves to the next token and returns the current one.
    fn advance(&mut self) -> Result<Token<'a>> {
        self.prev_end = self.token.end.at;
        let next = self.lexer.read(self.token.end)?;
        Ok(std::mem::replace(&mut self.token, next))
    }

    fn drop_token(&mut self) -> Result<()> {
        self.advance().map(drop)
    }

    fn peek(&self, kind: Kind) -> bool {
        self.token.kind == kind
    }

    /// Consumes the current token if it is of the given kind.
    fn skip(&mut self, kind: Kind) -> Result<bool> {
        if self.token.kind != kind {
            return Ok(false);
        }
        self.advance()?;
        Ok(true)
    }

    fn expect(&mut self, kind: Kind) -> Result<Token<'a>> {
        if self.token.kind == kind {
            return self.advance();
        }
        Err(self.error(self.token.start, format!("Expected {}, found {}", kind.as_str(), self.token.describe())))
    }

    /// [`Self::expect`] for a token that is not looked at.
    fn consume(&mut self, kind: Kind) -> Result<()> {
        self.expect(kind).map(drop)
    }

    fn expect_keyword(&mut self, word: &str) -> Result<()> {
        if self.token.kind == Kind::Name && self.token.value == word {
            self.advance()?;
            return Ok(());
        }
        Err(self.error(self.token.start, format!("Expected \"{word}\", found {}", self.token.describe())))
    }

    fn error(&self, at: Pos, description: String) -> Box<GqlError> {
        Box::new(syntax_error(self.lexer.src, at.at, &description))
    }

    fn unexpected(&self, token: &Token<'_>) -> Box<GqlError> {
        self.error(token.start, format!("Unexpected {}", token.describe()))
    }

    /// Opens a nesting level; the caller closes it with `self.depth -= 1`
    /// (not needed after an error, which ends the parse).
    fn nest(&mut self) -> Result<()> {
        if self.depth == MAX_DEPTH {
            let what = format!("The document is nested too deeply (more than {MAX_DEPTH} levels).");
            return Err(self.error(self.token.start, what));
        }
        self.depth += 1;
        Ok(())
    }

    /// The location of a node from `start` to the last consumed token.
    fn loc(&self, start: Pos) -> Loc {
        // The source is known to be shorter than 4 GiB.
        Loc {
            start: start.at as u32,
            end: self.prev_end as u32,
            line: start.line as u32 + 1,
            column: (start.at - start.line_start) as u32 + 1,
        }
    }

    /// `open item* close`; with `required`, at least one item.
    fn many<T>(
        &mut self,
        open: Kind,
        item: impl Fn(&mut Self) -> Result<T>,
        close: Kind,
        required: bool,
    ) -> Result<Vec<T>> {
        let start = self.token.start;
        self.consume(open)?;
        let mut items = Vec::new();
        while !self.skip(close)? {
            items.push(item(self)?);
        }
        if required && items.is_empty() {
            return Err(self.error(start, format!("Unexpected empty IN {}{}", open.as_str(), close.as_str())));
        }
        Ok(items)
    }

    // Document.

    fn definition(&mut self) -> Result<Definition> {
        let keyword = match self.token.kind {
            Kind::BraceL => return self.operation(),
            Kind::Name => self.token.clone(),
            // A description; the keyword follows it.
            Kind::String | Kind::BlockString => self.lexer.read(self.token.end)?,
            _ => return Err(self.unexpected(&self.token)),
        };
        if keyword.kind != Kind::Name {
            return Err(self.unexpected(&keyword));
        }
        match &*keyword.value {
            "query" | "mutation" | "subscription" => self.operation(),
            "fragment" => self.fragment_definition(),
            word => match self.type_system_definition(word) {
                Some(def) => def,
                None => Err(self.unexpected(&keyword)),
            },
        }
    }

    // Operations.

    fn operation(&mut self) -> Result<Definition> {
        let start = self.token.start;
        if self.peek(Kind::BraceL) {
            let selection_set = self.selection_set()?;
            return Ok(Definition::Operation(Arc::new(OperationDefinition {
                operation: OperationType::Query,
                name: None,
                variable_definitions: Vec::new(),
                directives: Vec::new(),
                selection_set,
                loc: self.loc(start),
            })));
        }
        let operation = self.operation_type()?;
        let name = if self.peek(Kind::Name) { Some(self.name()?) } else { None };
        let variable_definitions = if self.peek(Kind::ParenL) {
            self.many(Kind::ParenL, Self::variable_definition, Kind::ParenR, true)?
        } else {
            Vec::new()
        };
        Ok(Definition::Operation(Arc::new(OperationDefinition {
            operation,
            name,
            variable_definitions,
            directives: self.directives()?,
            selection_set: self.selection_set()?,
            loc: self.loc(start),
        })))
    }

    fn operation_type(&mut self) -> Result<OperationType> {
        let token = self.expect(Kind::Name)?;
        match &*token.value {
            "query" => Ok(OperationType::Query),
            "mutation" => Ok(OperationType::Mutation),
            "subscription" => Ok(OperationType::Subscription),
            _ => Err(self.unexpected(&token)),
        }
    }

    /// `Variable : Type DefaultValue?`
    fn variable_definition(&mut self) -> Result<VariableDefinition> {
        let start = self.token.start;
        let variable = self.variable()?;
        self.consume(Kind::Colon)?;
        // graphql-go parses a definition without a type, and panics when it
        // validates it.
        let at = self.token.clone();
        let ty = self.type_ref()?.ok_or_else(|| self.unexpected(&at))?;
        let default_value = if self.skip(Kind::Equals)? { Some(self.value(true)?) } else { None };
        Ok(VariableDefinition { variable, ty, default_value, loc: self.loc(start) })
    }

    fn variable(&mut self) -> Result<Name> {
        self.consume(Kind::Dollar)?;
        self.name()
    }

    fn name(&mut self) -> Result<Name> {
        let token = self.expect(Kind::Name)?;
        Ok(Name { value: Arc::from(&*token.value), loc: self.loc(token.start) })
    }

    fn selection_set(&mut self) -> Result<Arc<SelectionSet>> {
        let start = self.token.start;
        self.nest()?;
        let selections = self.many(Kind::BraceL, Self::selection, Kind::BraceR, true)?;
        self.depth -= 1;
        Ok(Arc::new(SelectionSet { selections, loc: self.loc(start) }))
    }

    fn selection(&mut self) -> Result<Selection> {
        if self.peek(Kind::Spread) { self.fragment() } else { self.field() }
    }

    /// `Alias? Name Arguments? Directives? SelectionSet?`
    fn field(&mut self) -> Result<Selection> {
        let mut field = self.field_head()?;
        if self.peek(Kind::BraceL) {
            field.selection_set = Some(self.selection_set()?);
            field.loc.end = self.prev_end as u32;
        }
        Ok(Selection::Field(Arc::from(field)))
    }

    /// A field up to its selection set. Boxed to keep it off the stack while
    /// the selection set is parsed.
    fn field_head(&mut self) -> Result<Box<Field>> {
        let start = self.token.start;
        let mut name = self.name()?;
        let mut alias = None;
        if self.skip(Kind::Colon)? {
            alias = Some(std::mem::replace(&mut name, self.name()?));
        }
        let arguments = self.arguments()?;
        let directives = self.directives()?;
        Ok(Box::new(Field { alias, name, arguments, directives, selection_set: None, loc: self.loc(start) }))
    }

    fn arguments(&mut self) -> Result<Vec<Argument>> {
        if !self.peek(Kind::ParenL) {
            return Ok(Vec::new());
        }
        self.many(Kind::ParenL, Self::argument, Kind::ParenR, true)
    }

    fn argument(&mut self) -> Result<Argument> {
        let start = self.token.start;
        let name = self.name()?;
        self.consume(Kind::Colon)?;
        let value = self.value(false)?;
        Ok(Argument { name, value, loc: self.loc(start) })
    }

    // Fragments.

    /// `... FragmentName Directives?` or
    /// `... TypeCondition? Directives? SelectionSet`
    fn fragment(&mut self) -> Result<Selection> {
        let start = self.token.start;
        self.consume(Kind::Spread)?;
        let on = self.token.value == "on";
        if self.peek(Kind::Name) && !on {
            let name = self.name()?;
            let directives = self.directives()?;
            return Ok(Selection::FragmentSpread(Arc::new(FragmentSpread { name, directives, loc: self.loc(start) })));
        }
        let mut type_condition = None;
        if on {
            self.advance()?;
            type_condition = Some(self.named_type()?);
        }
        Ok(Selection::InlineFragment(Arc::new(InlineFragment {
            type_condition,
            directives: self.directives()?,
            selection_set: self.selection_set()?,
            loc: self.loc(start),
        })))
    }

    fn fragment_definition(&mut self) -> Result<Definition> {
        let start = self.token.start;
        self.expect_keyword("fragment")?;
        if self.token.value == "on" {
            return Err(self.unexpected(&self.token));
        }
        let name = self.name()?;
        self.expect_keyword("on")?;
        Ok(Definition::Fragment(Arc::new(FragmentDefinition {
            name,
            type_condition: self.named_type()?,
            directives: self.directives()?,
            selection_set: self.selection_set()?,
            loc: self.loc(start),
        })))
    }

    // Values.

    /// A literal or, unless `constant`, a variable.
    fn value(&mut self, constant: bool) -> Result<ValueNode> {
        let start = self.token.start;
        let kind = match self.token.kind {
            Kind::BracketL => {
                self.nest()?;
                let items = self.many(Kind::BracketL, |p| p.value(constant), Kind::BracketR, false)?;
                self.depth -= 1;
                ValueKind::List(items)
            }
            Kind::BraceL => {
                self.nest()?;
                let fields = self.many(Kind::BraceL, |p| p.object_field(constant), Kind::BraceR, false)?;
                self.depth -= 1;
                ValueKind::Object(fields)
            }
            _ => self.simple_value(constant)?,
        };
        Ok(ValueNode { kind, loc: self.loc(start) })
    }

    /// A value that contains no others.
    fn simple_value(&mut self, constant: bool) -> Result<ValueKind> {
        Ok(match self.token.kind {
            Kind::Int => ValueKind::Int(self.advance()?.value.into()),
            Kind::Float => ValueKind::Float(self.advance()?.value.into()),
            Kind::String | Kind::BlockString => ValueKind::String(self.advance()?.value.into()),
            Kind::Name => {
                let word = self.advance()?.value;
                match &*word {
                    "true" => ValueKind::Boolean(true),
                    "false" => ValueKind::Boolean(false),
                    "null" => ValueKind::Null,
                    _ => ValueKind::Enum(word.into()),
                }
            }
            Kind::Dollar if !constant => ValueKind::Variable(self.variable()?),
            _ => return Err(self.unexpected(&self.token)),
        })
    }

    fn object_field(&mut self, constant: bool) -> Result<ObjectField> {
        let start = self.token.start;
        let name = self.name()?;
        self.consume(Kind::Colon)?;
        let value = self.value(constant)?;
        Ok(ObjectField { name, value, loc: self.loc(start) })
    }

    // Directives.

    fn directives(&mut self) -> Result<Vec<Directive>> {
        let mut directives = Vec::new();
        while self.peek(Kind::At) {
            let start = self.token.start;
            self.advance()?;
            let name = self.name()?;
            let arguments = self.arguments()?;
            directives.push(Directive { name, arguments, loc: self.loc(start) });
        }
        Ok(directives)
    }

    // Types.

    /// A type reference, `None` if there is no complete one. graphql-go does
    /// not check what closes a list, and leaves out what it cannot read.
    fn type_ref(&mut self) -> Result<Option<Type>> {
        let start = self.token.start;
        let mut ty = match self.token.kind {
            Kind::BracketL => {
                self.nest()?;
                self.drop_token()?;
                let of = self.type_ref()?;
                self.drop_token()?;
                self.depth -= 1;
                of.map(|of| Type::List(Box::new(of), self.loc(start)))
            }
            Kind::BracketR => {
                self.drop_token()?;
                None
            }
            Kind::Name => Some(Type::Named(self.named_type()?)),
            _ => None,
        };
        if self.skip(Kind::Bang)? {
            ty = ty.map(|of| Type::NonNull(Box::new(of), self.loc(start)));
        }
        Ok(ty)
    }

    fn named_type(&mut self) -> Result<NamedType> {
        let name = self.name()?;
        let loc = name.loc;
        Ok(NamedType { name, loc })
    }
}
