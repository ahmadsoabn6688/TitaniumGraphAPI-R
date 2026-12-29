//! The cases of graphql-go's lexer_test.go, parser_test.go and
//! schema_parser_test.go, and what differs from it.

use super::*;

fn lex(src: &str) -> Result<Token<'_>> {
    Lexer { src }.read(Pos::default())
}

/// Source, kind, start and end offsets, value.
#[track_caller]
fn assert_tokens(cases: &[(&str, Kind, usize, usize, &str)]) {
    for (src, kind, start, end, value) in cases {
        let t = lex(src).unwrap();
        assert_eq!((t.kind, t.start.at, t.end.at, &*t.value), (*kind, *start, *end, *value), "{src:?}");
    }
}

/// Source, location and description, and the excerpt below it.
#[track_caller]
fn assert_lex_errors(cases: &[(&str, &str, &str)]) {
    for (src, message, excerpt) in cases {
        let wanted = format!("Syntax Error GraphQL request {message}\n\n{excerpt}\n");
        assert_eq!(lex(src).unwrap_err().message, wanted, "{src:?}");
    }
}

fn first_line(src: &str) -> String {
    let e = parse(src).unwrap_err();
    e.message.lines().next().unwrap().strip_prefix("Syntax Error GraphQL request ").unwrap().to_owned()
}

/// Source, location and description.
#[track_caller]
fn assert_errors(cases: &[(&str, &str)]) {
    for (src, message) in cases {
        assert_eq!(first_line(src), *message, "{src:?}");
    }
}

#[track_caller]
fn assert_parses(sources: &[&str]) {
    for src in sources {
        if let Err(e) = parse(src) {
            panic!("{e}");
        }
    }
}

fn operation(src: &str) -> Arc<OperationDefinition> {
    match parse(src).unwrap().definitions.swap_remove(0) {
        Definition::Operation(op) => op,
        d => panic!("{d:?}"),
    }
}

fn first_field(set: &SelectionSet) -> &Field {
    match &set.selections[0] {
        Selection::Field(f) => f,
        s => panic!("{s:?}"),
    }
}

/// The value of the first argument of the first field.
fn value(literal: &str) -> ValueKind {
    first_field(&operation(&format!("{{ f(a: {literal}) }}")).selection_set).arguments[0].value.kind.clone()
}

fn string(literal: &str) -> String {
    match value(literal) {
        ValueKind::String(s) => s.to_string(),
        v => panic!("{v:?}"),
    }
}

// Lexer.

#[test]
fn describes_tokens() {
    for (src, expected) in [("foo", "Name \"foo\""), ("\"foo\"", "String \"foo\""), ("\"\"", "String"), ("", "EOF")] {
        assert_eq!(lex(src).unwrap().describe(), expected);
    }
}

#[test]
fn skips_ignored() {
    assert_tokens(&[
        ("\n\n    foo\n\n", Kind::Name, 6, 9, "foo"),
        ("\n    #comment\n    foo#comment\n", Kind::Name, 18, 21, "foo"),
        (",,,foo,,,", Kind::Name, 3, 6, "foo"),
        ("", Kind::Eof, 0, 0, ""),
        // Offsets are in bytes.
        ("\u{FEFF} foo", Kind::Name, 4, 7, "foo"),
        ("# \u{444}\nfoo", Kind::Name, 5, 8, "foo"),
    ]);
}

#[test]
fn names_and_punctuation() {
    assert_tokens(&[
        ("simple", Kind::Name, 0, 6, "simple"),
        ("Capital", Kind::Name, 0, 7, "Capital"),
        ("_a1-", Kind::Name, 0, 3, "_a1"),
        ("!", Kind::Bang, 0, 1, ""),
        ("$", Kind::Dollar, 0, 1, ""),
        ("&", Kind::Amp, 0, 1, ""),
        ("(", Kind::ParenL, 0, 1, ""),
        (")", Kind::ParenR, 0, 1, ""),
        ("...", Kind::Spread, 0, 3, ""),
        (":", Kind::Colon, 0, 1, ""),
        ("=", Kind::Equals, 0, 1, ""),
        ("@", Kind::At, 0, 1, ""),
        ("[", Kind::BracketL, 0, 1, ""),
        ("]", Kind::BracketR, 0, 1, ""),
        ("{", Kind::BraceL, 0, 1, ""),
        ("|", Kind::Pipe, 0, 1, ""),
        ("}", Kind::BraceR, 0, 1, ""),
    ]);
}

#[test]
fn numbers() {
    for int in ["4", "-4", "9", "0", "-0"] {
        assert_tokens(&[(int, Kind::Int, 0, int.len(), int)]);
    }
    for float in [
        "4.123",
        "-4.123",
        "0.123",
        "123e4",
        "123E4",
        "123e-4",
        "123e+4",
        "-1.123e4",
        "-1.123E4",
        "-1.123e-4",
        "-1.123e+4",
        "-1.123e4567",
    ] {
        assert_tokens(&[(float, Kind::Float, 0, float.len(), float)]);
    }
    assert_lex_errors(&[
        ("00", "(1:2) Invalid number, unexpected digit after 0: \"0\".", "1: 00\n    ^"),
        ("+1", "(1:1) Unexpected character \"+\".", "1: +1\n   ^"),
        ("1.", "(1:3) Invalid number, expected digit but got: <EOF>.", "1: 1.\n     ^"),
        (".123", "(1:1) Unexpected character \".\".", "1: .123\n   ^"),
        ("1.A", "(1:3) Invalid number, expected digit but got: \"A\".", "1: 1.A\n     ^"),
        ("-A", "(1:2) Invalid number, expected digit but got: \"A\".", "1: -A\n    ^"),
        ("1.0e", "(1:5) Invalid number, expected digit but got: <EOF>.", "1: 1.0e\n       ^"),
        ("1.0eA", "(1:5) Invalid number, expected digit but got: \"A\".", "1: 1.0eA\n       ^"),
    ]);
    // A dash is no part of a name.
    let src = "a-b";
    let a = lex(src).unwrap();
    assert_eq!((&*a.value, a.end.at), ("a", 1));
    let e = Lexer { src }.read(a.end).unwrap_err();
    let wanted =
        "Syntax Error GraphQL request (1:3) Invalid number, expected digit but got: \"b\".\n\n1: a-b\n     ^\n";
    assert_eq!(e.message, wanted);
}

#[test]
fn strings() {
    assert_tokens(&[
        (r#""simple""#, Kind::String, 0, 8, "simple"),
        (r#"" white space ""#, Kind::String, 0, 15, " white space "),
        (r#""quote \"""#, Kind::String, 0, 10, "quote \""),
        (r#""escaped \n\r\b\t\f""#, Kind::String, 0, 20, "escaped \n\r\u{8}\t\u{c}"),
        (r#""slashes \\ \/""#, Kind::String, 0, 15, "slashes \\ /"),
        (r#""unicode \u1234\u5678\u90AB\uCDEF""#, Kind::String, 0, 34, "unicode \u{1234}\u{5678}\u{90AB}\u{CDEF}"),
        ("\"unicode фы世界\"", Kind::String, 0, 20, "unicode фы世界"),
        ("\"фы世界\"", Kind::String, 0, 12, "фы世界"),
        ("\"Has a фы世界 multi-byte character.\"", Kind::String, 0, 40, "Has a фы世界 multi-byte character."),
        // A surrogate pair is one character, half of one is none.
        (r#""\uD83D\uDE00""#, Kind::String, 0, 14, "\u{1F600}"),
        (r#""\uD83D \uDE00\uD83D""#, Kind::String, 0, 21, "\u{FFFD} \u{FFFD}\u{FFFD}"),
    ]);
}

#[test]
fn string_errors() {
    assert_lex_errors(&[
        ("\"", "(1:2) Unterminated string.", "1: \"\n    ^"),
        ("\"no end quote", "(1:14) Unterminated string.", "1: \"no end quote\n                ^"),
        (
            "\"contains unescaped \u{7} control char\"",
            r#"(1:21) Invalid character within String: "\\u0007"."#,
            "1: \"contains unescaped \\u0007 control char\"\n                       ^",
        ),
        (
            "\"null-byte is not \0 end of file\"",
            r#"(1:19) Invalid character within String: "\\u0000"."#,
            "1: \"null-byte is not \\u0000 end of file\"\n                     ^",
        ),
        ("\"multi\nline\"", "(1:7) Unterminated string.", "1: \"multi\n         ^\n2: line\""),
        ("\"multi\rline\"", "(1:7) Unterminated string.", "1: \"multi\n         ^\n2: line\""),
    ]);
    for (escape, shown) in [
        ("z esc\"", r"\\z."),
        ("x esc\"", r"\\x."),
        ("u1 esc\"", r"\u1 es"),
        ("u0XX1 esc\"", r"\u0XX1"),
        ("uXXXX esc\"", r"\uXXXX"),
        ("uFXXX esc\"", r"\uFXXX"),
        ("uXXXF esc\"", r"\uXXXF"),
        ("u123", r"\u123"),
    ] {
        let src = format!("\"bad \\{escape}");
        assert_lex_errors(&[(
            &src,
            &format!("(1:7) Invalid character escape sequence: {shown}"),
            &format!("1: {src}\n         ^"),
        )]);
    }
    // Columns within a string count characters.
    assert_lex_errors(&[(
        "\"bфы世ыы𠱸d \\uXXXF esc\"",
        r"(1:12) Invalid character escape sequence: \uXXXF",
        "1: \"bфы世ыы𠱸d \\uXXXF esc\"\n              ^",
    )]);
}

#[test]
fn block_strings() {
    let indented = "
				\"\"\"
						my great description
						spans multiple lines

						with breaks
				\"\"\"
			";
    assert_tokens(&[
        (r#""""""""#, Kind::BlockString, 0, 6, ""),
        (r#""""simple""""#, Kind::BlockString, 0, 12, "simple"),
        (r#"""" white space """"#, Kind::BlockString, 0, 19, " white space "),
        ("\n\t\t\t\t\"\"\"  white space \"\"\"\n\"\"\"x\"\"\"", Kind::BlockString, 5, 25, "  white space "),
        (indented, Kind::BlockString, 5, 89, "my great description\nspans multiple lines\n\nwith breaks"),
        (r#""""contains " quote""""#, Kind::BlockString, 0, 22, r#"contains " quote"#),
        (r#""""contains \""" triplequote""""#, Kind::BlockString, 0, 31, r#"contains """ triplequote"#),
        ("\"\"\"multi\nline\"\"\"", Kind::BlockString, 0, 16, "multi\nline"),
        ("\"\"\"multi\rline\r\nnormalized\"\"\"", Kind::BlockString, 0, 28, "multi\nline\nnormalized"),
        (r#""""unescaped \n\r\b\t\f\u1234""""#, Kind::BlockString, 0, 32, r"unescaped \n\r\b\t\f\u1234"),
        (r#""""slashes \\ \/""""#, Kind::BlockString, 0, 19, r"slashes \\ \/"),
        // The first line is no measure of the indentation, and not cut.
        ("\"\"\"first\n    second\n      third\"\"\"", Kind::BlockString, 0, 34, "first\nsecond\n  third"),
    ]);
    assert_lex_errors(&[
        (r#"""""#, "(1:4) Unterminated string.", "1: \"\"\"\n      ^"),
        (r#""""no end quote"#, "(1:16) Unterminated string.", "1: \"\"\"no end quote\n                  ^"),
        (
            "\"\"\"contains unescaped \u{7} control char\"\"\"",
            r#"(1:23) Invalid character within String: "\\u0007"."#,
            "1: \"\"\"contains unescaped \\u0007 control char\"\"\"\n                         ^",
        ),
        (
            "\"\"\"null-byte is not \0 end of file\"\"\"",
            r#"(1:21) Invalid character within String: "\\u0000"."#,
            "1: \"\"\"null-byte is not \\u0000 end of file\"\"\"\n                       ^",
        ),
    ]);
}

#[test]
fn unexpected_characters() {
    assert_lex_errors(&[
        ("\u{7}", r#"(1:1) Invalid character "\\u0007""#, "1: \\u0007\n   ^"),
        ("..", "(1:1) Unexpected character \".\".", "1: ..\n   ^"),
        ("?", "(1:1) Unexpected character \"?\".", "1: ?\n   ^"),
        ("\u{203B}", r#"(1:1) Unexpected character "\\u203B"."#, "1: \u{203B}\n   ^"),
        ("ф", r#"(1:1) Unexpected character "\\u0444"."#, "1: ф\n   ^"),
        ("\n\n    ?\n\n", "(3:5) Unexpected character \"?\".", "2: \n3:     ?\n       ^\n4: "),
    ]);
    // The line numbers of the excerpt are aligned.
    let e = parse(&format!("{}?\n}}", "{ a }\n".repeat(9))).unwrap_err();
    let wanted = "Syntax Error GraphQL request (10:1) Unexpected character \"?\".\n\n 9: { a }\n10: ?\n    ^\n11: }\n";
    assert_eq!(e.message, wanted);
    assert_eq!((e.locations[0].line, e.locations[0].column), (10, 1));
}

// Parser.

#[test]
fn useful_errors() {
    let e = parse("{").unwrap_err();
    assert_eq!(e.message, "Syntax Error GraphQL request (1:2) Expected Name, found EOF\n\n1: {\n    ^\n");
    assert_eq!((e.locations[0].line, e.locations[0].column), (1, 2));
    assert_errors(&[
        ("query _ {\n  me {\n    id`\n  }\n}", "(3:7) Unexpected character \"`\"."),
        ("{ ...MissingOn }\nfragment MissingOn Type\n", "(2:20) Expected \"on\", found Name \"Type\""),
        ("{ field: {} }", "(1:10) Expected Name, found {"),
        ("notanoperation Foo { field }", "(1:1) Unexpected Name \"notanoperation\""),
        ("...", "(1:1) Unexpected ..."),
        ("query", "(1:6) Expected {, found EOF"),
        ("query Foo($x: Complex = { a: { b: [ $var ] } }) { field }", "(1:37) Unexpected $"),
        ("fragment on on on { on }", "(1:10) Unexpected Name \"on\""),
        ("{ ...on }'", "(1:9) Expected Name, found }"),
        ("{ }", "(1:1) Unexpected empty IN {}"),
        ("{ a() }", "(1:4) Unexpected empty IN ()"),
        ("query () { a }", "(1:7) Unexpected empty IN ()"),
        ("\"text\" 1", "(1:8) Unexpected Int \"1\""),
    ]);
}

#[test]
fn empty_documents() {
    for src in ["", " \n,", "# only a comment", "\u{FEFF}"] {
        assert!(parse(src).unwrap().definitions.is_empty(), "{src:?}");
    }
}

#[test]
fn operations() {
    assert_parses(&[
        "{ field(complex: { a: { b: [ $var ] } }) }",
        "subscription Foo { subscriptionField }",
        "mutation { mutationField }",
        "subscription { subscriptionField }",
        "mutation Foo { mutationField }",
        "\u{FEFF}query { field }",
    ]);
    for (src, expected) in [
        ("{ a }", (OperationType::Query, None)),
        ("query Q { a }", (OperationType::Query, Some("Q"))),
        ("mutation { a }", (OperationType::Mutation, None)),
        ("subscription S { a }", (OperationType::Subscription, Some("S"))),
    ] {
        let op = operation(src);
        assert_eq!((op.operation, op.name.as_ref().map(|n| &*n.value)), expected, "{src}");
    }
}

#[test]
fn keywords_as_names() {
    for word in ["on", "fragment", "query", "mutation", "subscription", "true", "false"] {
        // A fragment cannot be named `on`.
        let fragment = if word == "on" { "a" } else { word };
        assert_parses(&[&format!(
            "query {word} {{ ... {fragment} ... on {word} {{ field }} }}
             fragment {fragment} on Type {{ {word}({word}: ${word}) @{word}({word}: ${word}) }}"
        )]);
    }
}

#[test]
fn values() {
    let shown = format!("{:?}", value("[1, -2.5e3, \"a\", true, false, null, RED, {k: $v, n: null}, []]"));
    let parts =
        ["Int(\"1\")", "Float(\"-2.5e3\")", "String(\"a\")", "Boolean(true)", "Boolean(false)", "Enum(\"RED\")"];
    for part in parts {
        assert!(shown.contains(part), "{shown}");
    }
    assert!(matches!(value("$v"), ValueKind::Variable(n) if &*n.value == "v"));
    // graphql-go v0.8.1 has no null literal: "Unexpected Name \"null\"".
    assert!(matches!(value("null"), ValueKind::Null));
    assert_eq!(shown.matches("Null").count(), 2, "{shown}");
    assert_parses(&["query($x: Int = null, $y: [Int] = [null]) { f(a: null, b: {c: null}) }"]);
    assert_eq!(string(r#""a\u0041""#), "aA");
    assert_eq!(string("\"\"\"\n  a\n    b\n\"\"\""), "a\n  b");
    assert_eq!(string("\"Has a фы世界 multi-byte character.\""), "Has a фы世界 multi-byte character.");
}

#[test]
fn variable_types() {
    let op = operation("query ($a: [Int!]!, $b: T = [1]) { a }");
    let [a, b] = &op.variable_definitions[..] else { panic!("{op:?}") };
    let Type::NonNull(list, _) = &a.ty else { panic!("{a:?}") };
    let Type::List(item, _) = &**list else { panic!("{a:?}") };
    assert!(matches!(&**item, Type::NonNull(n, _) if matches!(&**n, Type::Named(n) if &*n.name.value == "Int")));
    assert!(a.default_value.is_none() && b.default_value.is_some());
    // Without a type there is nothing to validate against. What closes a
    // list does not matter.
    assert_errors(&[
        ("query ($a: ) { a }", "(1:12) Unexpected )"),
        ("query ($a: []) { a }", "(1:12) Unexpected ["),
        ("query ($a: !) { a }", "(1:12) Unexpected !"),
    ]);
    assert_parses(&["query ($a: [Int}) { a }"]);
}

/// Offsets (and lines and columns) of `{ node(id: 4) { id, name } }`.
#[test]
fn locations() {
    let at = |l: Loc| (l.start, l.end, l.line, l.column);
    let op = operation("{\n  node(id: 4) {\n    id,\n    name\n  }\n}\n");
    assert_eq!(at(op.loc), (0, 40, 1, 1));
    assert_eq!(at(op.selection_set.loc), (0, 40, 1, 1));
    let node = first_field(&op.selection_set);
    assert_eq!(at(node.loc), (4, 38, 2, 3));
    assert_eq!(at(node.name.loc), (4, 8, 2, 3));
    let arg = &node.arguments[0];
    assert_eq!((at(arg.loc), at(arg.name.loc)), ((9, 14, 2, 8), (9, 11, 2, 8)));
    assert_eq!(at(arg.value.loc), (13, 14, 2, 12));
    let inner = node.selection_set.as_ref().unwrap();
    assert_eq!(at(inner.loc), (16, 38, 2, 15));
    let [Selection::Field(id), Selection::Field(name)] = &inner.selections[..] else { panic!("{inner:?}") };
    assert_eq!((at(id.loc), at(name.loc)), ((22, 24, 3, 5), (30, 34, 4, 5)));

    // Columns count bytes; `\r\n` is one line terminator.
    let op = operation("# фы世界\r\n{ a(b: \"фы\") c }");
    let [Selection::Field(a), Selection::Field(c)] = &op.selection_set.selections[..] else { panic!("{op:?}") };
    assert_eq!((a.loc.line, a.loc.column, c.loc.line, c.loc.column), (2, 3, 2, 16));
    // Lines within a block string count, too.
    let op = operation("{ a(b: \"\"\"x\ny\n\"\"\") c }");
    let Some(Selection::Field(c)) = op.selection_set.selections.get(1) else { panic!("{op:?}") };
    assert_eq!((c.loc.line, c.loc.column), (3, 6));
}

#[test]
fn kitchen_sink() {
    let doc = parse(KITCHEN_SINK).unwrap();
    assert_eq!(doc.definitions.len(), 5);
    let kinds: Vec<_> = parse(SCHEMA_KITCHEN_SINK)
        .unwrap()
        .definitions
        .into_iter()
        .map(|d| match d {
            Definition::TypeSystem { kind, name, .. } => (kind, name.map_or(String::new(), |n| n.value.to_string())),
            d => panic!("{d:?}"),
        })
        .collect();
    let kinds: Vec<_> = kinds.iter().map(|(k, n)| (*k, n.as_str())).collect();
    assert_eq!(
        kinds,
        [
            ("SchemaDefinition", ""),
            ("ObjectDefinition", "Foo"),
            ("ObjectDefinition", "AnnotatedObject"),
            ("InterfaceDefinition", "Bar"),
            ("InterfaceDefinition", "AnnotatedInterface"),
            ("UnionDefinition", "Feed"),
            ("UnionDefinition", "AnnotatedUnion"),
            ("ScalarDefinition", "CustomScalar"),
            ("ScalarDefinition", "AnnotatedScalar"),
            ("EnumDefinition", "Site"),
            ("EnumDefinition", "AnnotatedEnum"),
            ("InputObjectDefinition", "InputType"),
            ("InputObjectDefinition", "AnnotatedInput"),
            ("TypeExtensionDefinition", "Foo"),
            ("TypeExtensionDefinition", "Foo"),
            ("ObjectDefinition", "NoFields"),
            ("DirectiveDefinition", "skip"),
            ("DirectiveDefinition", "include"),
        ]
    );
}

#[test]
fn type_system_definitions() {
    for (src, kind, start, end) in [
        ("\ntype Hello {\n  world: String\n}", "ObjectDefinition", 1, 31),
        ("\nextend type Hello {\n  world: String\n}", "TypeExtensionDefinition", 1, 38),
        ("\ntype Hello {\n  world: String!\n}", "ObjectDefinition", 1, 32),
        ("type Hello implements World { }", "ObjectDefinition", 0, 31),
        ("type Hello implements Wo & rld { }", "ObjectDefinition", 0, 34),
        ("type Hello implements & Wo & rld { }", "ObjectDefinition", 0, 36),
        ("enum Hello { WORLD }", "EnumDefinition", 0, 20),
        ("enum Hello { WO, RLD }", "EnumDefinition", 0, 22),
        ("\ninterface Hello {\n  world: String\n}", "InterfaceDefinition", 1, 36),
        ("\ntype Hello {\n  world(flag: Boolean): String\n}", "ObjectDefinition", 1, 46),
        ("\ntype Hello {\n  world(flag: Boolean = true): String\n}", "ObjectDefinition", 1, 53),
        ("\ntype Hello {\n  world(things: [String]): String\n}", "ObjectDefinition", 1, 49),
        ("\ntype Hello {\n  world(argOne: Boolean, argTwo: Int): String\n}", "ObjectDefinition", 1, 61),
        ("union Hello = World", "UnionDefinition", 0, 19),
        ("union Hello = Wo | Rld", "UnionDefinition", 0, 22),
        ("scalar Hello", "ScalarDefinition", 0, 12),
        ("\ninput Hello {\n  world: String\n}", "InputObjectDefinition", 1, 32),
    ] {
        match &parse(src).unwrap().definitions[..] {
            [Definition::TypeSystem { kind: k, name: Some(name), loc }] => {
                assert_eq!((*k, &*name.value, loc.start, loc.end), (kind, "Hello", start, end), "{src}");
            }
            d => panic!("{d:?}"),
        }
    }
    let e = parse("\ninput Hello {\n  world(foo: Int): String\n}").unwrap_err();
    assert_eq!(
        e.message,
        "Syntax Error GraphQL request (3:8) Expected :, found (\n\n2: input Hello {\n3:   world(foo: Int): String\n          \
         ^\n4: }\n"
    );
}

#[test]
fn descriptions() {
    assert_parses(&[
        "type Foo implements Bar { \"\"\"\nfoo is quite the field.\n\"\"\" foo: String! }",
        "type Foo implements Bar { foo(\"\"\"\ninput value comment\n\"\"\" bar: String!): String! }",
        "enum Site { \"description 1\" DESKTOP \"\"\"\ndescription 2\n\"\"\" MOBILE }",
        "\"cool skip\" directive @skip(if: Boolean!) on FIELD | FRAGMENT_SPREAD | INLINE_FRAGMENT",
        "\"\"\"\nInputType is indeed a type\n\"\"\" input InputType { key: String! answer: Int = 42 }",
        "\"\"\"\ndescription 2\n\"\"\" enum Site { DESKTOP MOBILE }",
        "\"\"\"\nCruft ...\n\"\"\" union Cruft = Foo | Bar",
        "\"\"\"\nBar\n\"\"\" interface  Bar { foo: String! }",
        "\"\"\"\n★ Foo ★\n\"\"\" type Foo implements Bar { foo: String! }",
        "\"\"\"\nReturns RFC666; includes timezone offset.\n\"\"\" scalar TimeWithZone",
    ]);
}

// Limits.

/// The parser, the validation and dropping the document recurse once per
/// level; a test's thread has the 2 MiB stack of a server's.
#[test]
fn nesting() {
    let nested =
        |n: usize, open: &str, inner: &str, close: &str| format!("{}{inner}{}", open.repeat(n), close.repeat(n));
    let sets = |n| nested(n, "{ a ", "", "}");
    let fragments = |n| format!("{{ {} }}", nested(n - 1, "... { ", "a", "}"));
    let lists = |n: usize| format!("{{ a(b: {}) }}", nested(n - 1, "[", "", "]"));
    let objects = |n: usize| format!("{{ a(b: {}) }}", nested(n - 1, "{c: ", "1", "}"));
    let types = |n| format!("query ($a: {}) {{ a }}", nested(n, "[", "Int", "]"));
    let sdl = |n: usize| format!("type A {{ a: {} }}", nested(n, "[", "Int", "]"));
    let all: [&dyn Fn(usize) -> String; 6] = [&sets, &fragments, &lists, &objects, &types, &sdl];
    for source in all {
        assert_parses(&[&source(MAX_DEPTH)]);
        let e = first_line(&source(MAX_DEPTH + 1));
        assert!(e.ends_with(") The document is nested too deeply (more than 500 levels)."), "{e}");
    }
    for open in ["{ a ", "{ a(b: [", "{ a(b: {c: ", "query ($a: [", "{ ... "] {
        let rest = open.rsplit(' ').find(|s| !s.is_empty()).unwrap_or(open);
        for src in [open.repeat(1 << 18), format!("{open}{}", rest.repeat(1 << 18))] {
            assert!(parse(&src).is_err());
        }
    }
    assert!(first_line(&format!("{{ a(b: {}", "[".repeat(1 << 20))).contains("nested too deeply"));
}

/// Nothing is scanned more than once, so these take milliseconds.
#[test]
fn long_documents() {
    let start = std::time::Instant::now();
    let long = 1 << 20;
    assert_parses(&[
        &format!("{{ {} }}", "a ".repeat(long / 2)),
        &format!("{{ a {} }}", "\n".repeat(long)),
        &format!("{{ a {} }}", "#\u{444}\n".repeat(long / 4)),
        &format!("{{ a(b: \"{}\") }}", "\\n".repeat(long / 2)),
        &format!("{{ a(b: \"\"\"{}\"\"\") }}", "\\\"\"\"\n".repeat(long / 5)),
        &format!("{{ a(b: [{}]) }}", "\"\"\"x\"\"\"".repeat(long / 7)),
    ]);
    for src in ["\"".repeat(long), "\"\"\"\n".repeat(long / 4), "\r".repeat(long) + "?", "?".repeat(long)] {
        assert!(parse(&src).is_err());
    }
    assert!(start.elapsed().as_secs() < 20, "{:?}", start.elapsed());
}

const KITCHEN_SINK: &str = r#"
# Filename: kitchen-sink.graphql

query namedQuery($foo: ComplexFooType, $bar: Bar = DefaultBarValue) {
  customUser: user(id: [987, 654]) {
    id,
    ... on User @defer {
      field2 {
        id ,
        alias: field1(first:10, after:$foo,) @include(if: $foo) {
          id,
          ...frag
        }
      }
    }
    ... @skip(unless: $foo) {
      id
    }
    ... {
      id
    }
  }
}

mutation favPost {
  fav(post: 123) @defer {
    post {
      id
    }
  }
}

subscription PostFavSubscription($input: StoryLikeSubscribeInput) {
  postFavSubscribe(input: $input) {
    post {
      favers {
        count
      }
      favSentence {
        text
      }
    }
  }
}

fragment frag on Follower {
  foo(size: $size, bar: $b, obj: {key: "value"})
}

{
  unnamed(truthyVal: true, falseyVal: false),
  query
}
"#;

const SCHEMA_KITCHEN_SINK: &str = r#"
# Filename: schema-kitchen-sink.graphql

schema {
  query: QueryType
  mutation: MutationType
}

type Foo implements Bar & Baz {
  one: Type
  two(argument: InputType!): Type
  three(argument: InputType, other: String): Int
  four(argument: String = "string"): String
  five(argument: [String] = ["string", "string"]): String
  six(argument: InputType = {key: "value"}): Type
}

type AnnotatedObject @onObject(arg: "value") {
  annotatedField(arg: Type = "default" @onArg): Type @onField
}

interface Bar {
  one: Type
  four(argument: String = "string"): String
}

interface AnnotatedInterface @onInterface {
  annotatedField(arg: Type @onArg): Type @onField
}

union Feed = Story | Article | Advert

union AnnotatedUnion @onUnion = A | B

scalar CustomScalar

scalar AnnotatedScalar @onScalar

enum Site {
  DESKTOP
  MOBILE
}

enum AnnotatedEnum @onEnum {
  ANNOTATED_VALUE @onEnumValue
  OTHER_VALUE
}

input InputType {
  key: String!
  answer: Int = 42
}

input AnnotatedInput @onInputObjectType {
  annotatedField: Type @onField
}

extend type Foo {
  seven(argument: [String]): Type
}

extend type Foo @onType {}

type NoFields {}

directive @skip(if: Boolean!) on FIELD | FRAGMENT_SPREAD | INLINE_FRAGMENT

directive @include(if: Boolean!)
  on FIELD
  | FRAGMENT_SPREAD
  | INLINE_FRAGMENT

"#;
