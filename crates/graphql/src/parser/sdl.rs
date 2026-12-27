//! Type system definitions: checked for syntax, then reduced to their kind.

use super::{Kind, Parser, Result};
use crate::ast::{Definition, Name};

impl Parser<'_> {
    /// The type system definition a keyword starts, or `None` if it starts
    /// none. The current token is the keyword or the description before it.
    pub(super) fn type_system_definition(&mut self, keyword: &str) -> Option<Result<Definition>> {
        type Parse<'a> = fn(&mut Parser<'a>) -> Result<Option<Name>>;
        let (kind, parse): (&'static str, Parse<'_>) = match keyword {
            "schema" => ("SchemaDefinition", Parser::schema_definition),
            "scalar" => ("ScalarDefinition", Parser::scalar_definition),
            "type" => ("ObjectDefinition", Parser::object_definition),
            "interface" => ("InterfaceDefinition", Parser::interface_definition),
            "union" => ("UnionDefinition", Parser::union_definition),
            "enum" => ("EnumDefinition", Parser::enum_definition),
            "input" => ("InputObjectDefinition", Parser::input_definition),
            "extend" => ("TypeExtensionDefinition", Parser::extension),
            "directive" => ("DirectiveDefinition", Parser::directive_definition),
            _ => return None,
        };
        let start = self.token.start;
        Some(parse(self).map(|name| Definition::TypeSystem { kind, name, loc: self.loc(start) }))
    }

    fn description(&mut self) -> Result<()> {
        if self.peek(Kind::String) || self.peek(Kind::BlockString) {
            self.advance()?;
        }
        Ok(())
    }

    /// `Description? keyword Name`
    fn type_header(&mut self, keyword: &str) -> Result<Name> {
        self.description()?;
        self.expect_keyword(keyword)?;
        self.name()
    }

    /// `schema Directives? { OperationTypeDefinition+ }`
    fn schema_definition(&mut self) -> Result<Option<Name>> {
        self.expect_keyword("schema")?;
        self.directives()?;
        let operation = |p: &mut Self| {
            p.operation_type()?;
            p.consume(Kind::Colon)?;
            p.named_type().map(drop)
        };
        self.many(Kind::BraceL, operation, Kind::BraceR, true)?;
        Ok(None)
    }

    fn scalar_definition(&mut self) -> Result<Option<Name>> {
        let name = self.type_header("scalar")?;
        self.directives()?;
        Ok(Some(name))
    }

    /// `type Name ImplementsInterfaces? Directives? { FieldDefinition* }`
    fn object_definition(&mut self) -> Result<Option<Name>> {
        let name = self.type_header("type")?;
        if self.token.value == "implements" {
            self.advance()?;
            // The optional leading ampersand. When what follows it cannot be
            // read, the `&` stays the current token and is reported instead.
            let _ = self.skip(Kind::Amp);
            loop {
                self.named_type()?;
                if !self.skip(Kind::Amp)? {
                    break;
                }
            }
        }
        self.directives()?;
        self.many(Kind::BraceL, Self::field_definition, Kind::BraceR, false)?;
        Ok(Some(name))
    }

    fn interface_definition(&mut self) -> Result<Option<Name>> {
        let name = self.type_header("interface")?;
        self.directives()?;
        self.many(Kind::BraceL, Self::field_definition, Kind::BraceR, false)?;
        Ok(Some(name))
    }

    /// `Description? Name ArgumentsDefinition? : Type Directives?`
    fn field_definition(&mut self) -> Result<()> {
        self.description()?;
        self.name()?;
        self.argument_definitions()?;
        self.consume(Kind::Colon)?;
        self.type_ref()?;
        self.directives()?;
        Ok(())
    }

    fn argument_definitions(&mut self) -> Result<()> {
        if self.peek(Kind::ParenL) {
            self.many(Kind::ParenL, Self::input_value_definition, Kind::ParenR, true)?;
        }
        Ok(())
    }

    /// `Description? Name : Type DefaultValue? Directives?`
    fn input_value_definition(&mut self) -> Result<()> {
        self.description()?;
        self.name()?;
        self.consume(Kind::Colon)?;
        self.type_ref()?;
        if self.skip(Kind::Equals)? {
            self.value(true)?;
        }
        self.directives()?;
        Ok(())
    }

    /// `union Name Directives? = NamedType (| NamedType)*`
    fn union_definition(&mut self) -> Result<Option<Name>> {
        let name = self.type_header("union")?;
        self.directives()?;
        self.consume(Kind::Equals)?;
        self.names_between_pipes()?;
        Ok(Some(name))
    }

    fn names_between_pipes(&mut self) -> Result<()> {
        loop {
            self.name()?;
            if !self.skip(Kind::Pipe)? {
                return Ok(());
            }
        }
    }

    fn enum_definition(&mut self) -> Result<Option<Name>> {
        let name = self.type_header("enum")?;
        self.directives()?;
        let value = |p: &mut Self| {
            p.description()?;
            p.name()?;
            p.directives().map(drop)
        };
        self.many(Kind::BraceL, value, Kind::BraceR, false)?;
        Ok(Some(name))
    }

    fn input_definition(&mut self) -> Result<Option<Name>> {
        let name = self.type_header("input")?;
        self.directives()?;
        self.many(Kind::BraceL, Self::input_value_definition, Kind::BraceR, false)?;
        Ok(Some(name))
    }

    /// `extend ObjectTypeDefinition`
    fn extension(&mut self) -> Result<Option<Name>> {
        self.expect_keyword("extend")?;
        self.object_definition()
    }

    /// `directive @ Name ArgumentsDefinition? on Name (| Name)*`
    fn directive_definition(&mut self) -> Result<Option<Name>> {
        self.description()?;
        self.expect_keyword("directive")?;
        self.consume(Kind::At)?;
        let name = self.name()?;
        self.argument_definitions()?;
        self.expect_keyword("on")?;
        self.names_between_pipes()?;
        Ok(Some(name))
    }
}
