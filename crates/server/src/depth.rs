//! server.max_query_depth: rejects documents whose selections nest too deep.

use std::collections::HashMap;

use gqlgate_graphql::ast::{Definition, Document, FragmentDefinition, Selection};

/// Rejects the document when any operation's selection nesting exceeds
/// `max_depth` (below 0 = no limit). Fragment spreads are followed (with
/// cycle protection; actual cycle rejection is the validator's job).
///
/// Cheap enough to run on every request: a document without fragment spreads
/// is walked once, with no more than one small allocation.
pub(crate) fn check_depth(doc: &Document, max_depth: i64) -> Result<(), String> {
    let Ok(max_depth) = usize::try_from(max_depth) else { return Ok(()) };
    let mut fragments = Fragments { doc, by_name: None };
    for def in &doc.definitions {
        let Definition::Operation(op) = def else { continue };
        let depth = depth_of(&op.selection_set.selections, &mut fragments);
        if depth > max_depth {
            return Err(format!("query depth {depth} exceeds the configured maximum of {max_depth}"));
        }
    }
    Ok(())
}

/// The document's fragments, indexed at the first spread.
///
/// Each fragment's depth is independent of where it is spread, so it is
/// remembered: this makes the whole scan linear in the document size. Without
/// it a document whose fragments each spread the next one twice (a legal,
/// non-cyclic fan-out) forces ~2^N visits, a tiny request that would peg a
/// CPU.
struct Fragments<'d> {
    doc: &'d Document,
    by_name: Option<HashMap<&'d str, Fragment<'d>>>,
}

struct Fragment<'d> {
    def: &'d FragmentDefinition,
    state: State,
}

#[derive(Clone, Copy)]
enum State {
    New,
    /// Being measured: spreading it again is a cycle, which contributes 0.
    Open,
    Depth(usize),
}

impl<'d> Fragments<'d> {
    fn get(&mut self, name: &str) -> Option<&mut Fragment<'d>> {
        let index = self.by_name.get_or_insert_with(|| {
            let fragments = self.doc.definitions.iter().filter_map(|d| match d {
                Definition::Fragment(f) => Some((&*f.name.value, Fragment { def: f, state: State::New })),
                _ => None,
            });
            fragments.collect()
        });
        index.get_mut(name)
    }
}

/// A selection set being measured.
struct Frame<'d> {
    selections: std::slice::Iter<'d, Selection>,
    /// The deepest selection so far.
    deepest: usize,
    /// What the set belongs to.
    of: Owner<'d>,
}

enum Owner<'d> {
    Operation,
    Field,
    InlineFragment,
    Fragment(&'d str),
}

/// Iterative: a document may chain any number of fragments.
fn depth_of<'d>(selections: &'d [Selection], fragments: &mut Fragments<'d>) -> usize {
    let frame = |selections: &'d [Selection], of| Frame { selections: selections.iter(), deepest: 0, of };
    let mut stack = vec![frame(selections, Owner::Operation)];
    while let Some(top) = stack.last_mut() {
        let depth = match top.selections.next() {
            Some(Selection::Field(f)) => match &f.selection_set {
                Some(set) => {
                    stack.push(frame(&set.selections, Owner::Field));
                    continue;
                }
                None => 1,
            },
            Some(Selection::InlineFragment(f)) => {
                stack.push(frame(&f.selection_set.selections, Owner::InlineFragment));
                continue;
            }
            Some(Selection::FragmentSpread(s)) => match fragments.get(&s.name.value) {
                Some(f) => match f.state {
                    State::Depth(d) => d,
                    State::Open => 0,
                    State::New => {
                        f.state = State::Open;
                        stack.push(frame(&f.def.selection_set.selections, Owner::Fragment(&s.name.value)));
                        continue;
                    }
                },
                None => 0,
            },
            None => {
                let depth = top.deepest;
                let depth = match top.of {
                    Owner::Operation => return depth,
                    Owner::Field => depth + 1,
                    Owner::InlineFragment => depth,
                    Owner::Fragment(name) => {
                        if let Some(f) = fragments.get(name) {
                            f.state = State::Depth(depth);
                        }
                        depth
                    }
                };
                stack.pop();
                depth
            }
        };
        if let Some(top) = stack.last_mut() {
            top.deepest = top.deepest.max(depth);
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use std::fmt::Write;
    use std::time::{Duration, Instant};

    use super::*;

    fn check(query: &str, max: i64) -> Result<(), String> {
        check_depth(&gqlgate_graphql::parse(query).unwrap(), max)
    }

    #[test]
    fn test_check_depth() {
        assert_eq!(check("query { posts { id title } }", 3), Ok(()));
        let deep = "query { posts { author { posts { author { posts { id } } } } } }";
        assert_eq!(check(deep, 3), Err("query depth 6 exceeds the configured maximum of 3".into()));
        assert!(check(deep, 5).is_err());
        assert_eq!(check(deep, 6), Ok(()));
        assert_eq!(check(deep, -1), Ok(()), "-1 must disable the check");
        assert_eq!(
            check("{ a ... on T { b { c } } }", 1),
            Err("query depth 2 exceeds the configured maximum of 1".into())
        );
        assert!(check("query A { a } query B { a { b { c } } }", 2).is_err(), "every operation counts");
    }

    #[test]
    fn test_check_depth_fragments() {
        let q = "query { posts { ...postFields } }
            fragment postFields on posts { author { posts { author { id } } } }";
        assert!(check(q, 3).is_err(), "fragment nesting must count toward depth");
        // Cyclic fragments must not hang the checker.
        let cyclic = "query { posts { ...a } }
            fragment a on posts { author { ...b } }
            fragment b on users { posts { ...a } }";
        assert_eq!(check(cyclic, 100), Ok(()));
        assert_eq!(check("{ a { ...missing } }", 1), Ok(()));
    }

    /// Guards against the exponential-blowup DoS: a document whose N
    /// fragments each spread the next one twice is legal and non-cyclic, but
    /// a naive traversal would visit ~2^N nodes. This must return quickly AND
    /// still measure the true depth through the fan-out.
    #[test]
    fn test_check_depth_fan_out() {
        let chain = |n: usize, body: &str| {
            let mut q = "query { ...f0 }\n".to_string();
            for i in 0..n {
                let spread = format!("...f{}", i + 1);
                writeln!(q, "fragment f{i} on T {{ {} }}", body.replace("$", &spread)).unwrap();
            }
            write!(q, "fragment f{n} on T {{ id }}").unwrap();
            q
        };
        let start = Instant::now();
        assert_eq!(
            check(&chain(60, "child { $ $ }"), 5),
            Err("query depth 61 exceeds the configured maximum of 5".into())
        );
        // A chain far longer than any stack could recurse.
        assert!(check(&chain(20_000, "child { $ }"), 5).is_err());
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
