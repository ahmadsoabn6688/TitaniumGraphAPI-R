//! The fragments of a document and how they refer to each other. Everything
//! here is iterative: chains of fragments can be as long as the document.

use std::collections::HashMap;

use crate::ast::*;
use crate::parser::MAX_DEPTH;

/// A fragment spread below a definition.
pub(super) struct Spread<'a> {
    pub node: &'a FragmentSpread,
    /// The index of the fragment, if there is one of that name.
    pub target: Option<usize>,
    /// The number of selection sets around the spread within its definition.
    depth: usize,
}

/// The spreads below a definition, in graphql-go's order: a selection set's
/// own spreads first, then those of its *last* nested set, and so on. The
/// order decides the order of errors.
pub(super) struct Spreads<'a> {
    pub list: Vec<Spread<'a>>,
    /// The nesting of the definition itself.
    depth: usize,
}

/// Fragment definitions, addressed by their index. When several share a
/// name, spreads refer to the last one.
pub(super) struct Fragments<'a> {
    pub defs: Vec<&'a FragmentDefinition>,
    by_name: HashMap<&'a str, usize>,
    /// Per definition.
    pub spreads: Vec<Spreads<'a>>,
    /// Per operation; empty if there are no fragments.
    pub operation_spreads: Vec<Spreads<'a>>,
}

impl<'a> Fragments<'a> {
    pub fn new(doc: &'a Document) -> Self {
        let mut defs: Vec<&'a FragmentDefinition> = Vec::new();
        for d in &doc.definitions {
            if let Definition::Fragment(f) = d {
                defs.push(f);
            }
        }
        let by_name = defs.iter().enumerate().map(|(i, f)| (&*f.name.value, i)).collect();
        let mut fragments = Self { defs, by_name, spreads: Vec::new(), operation_spreads: Vec::new() };
        if !fragments.defs.is_empty() {
            fragments.spreads = fragments.defs.iter().map(|f| fragments.spreads_below(&f.selection_set)).collect();
            fragments.operation_spreads = doc
                .definitions
                .iter()
                .filter_map(|d| match d {
                    Definition::Operation(op) => Some(fragments.spreads_below(&op.selection_set)),
                    _ => None,
                })
                .collect();
        }
        fragments
    }

    pub fn find(&self, name: &str) -> Option<usize> {
        self.by_name.get(name).copied()
    }

    /// The index spreads of the definition's name refer to.
    fn canonical(&self, def: usize) -> usize {
        self.find(&self.defs[def].name.value).unwrap_or(def)
    }

    fn spreads_below(&self, set: &'a SelectionSet) -> Spreads<'a> {
        let mut out = Spreads { list: Vec::new(), depth: 0 };
        let mut stack = vec![(set, 1)];
        while let Some((set, depth)) = stack.pop() {
            out.depth = out.depth.max(depth);
            for s in &set.selections {
                match s {
                    Selection::FragmentSpread(node) => {
                        out.list.push(Spread { node, target: self.find(&node.name.value), depth });
                    }
                    Selection::Field(f) => stack.extend(f.selection_set.as_deref().map(|s| (s, depth + 1))),
                    Selection::InlineFragment(f) => stack.push((&f.selection_set, depth + 1)),
                }
            }
        }
        out
    }

    /// Whether some selection is nested too deeply once every spread is
    /// replaced by its fragment. Whoever follows spreads may then recurse.
    pub fn too_deep(&self) -> bool {
        #[derive(Clone, Copy)]
        enum State {
            New,
            Open,
            Done(usize),
        }
        let mut state = vec![State::New; self.defs.len()];
        // Spreads leading back to an open fragment (cycles) are ignored; the
        // cycle rule reports them.
        let total = |state: &[State], s: &Spreads<'_>| {
            let through = s.list.iter().filter_map(|s| match state[s.target?] {
                State::Done(d) => Some(s.depth + d),
                _ => None,
            });
            through.fold(s.depth, usize::max)
        };
        for root in 0..self.defs.len() {
            let mut stack = vec![(root, 0)];
            while let Some((def, next)) = stack.last_mut() {
                let def = *def;
                if *next == 0 {
                    if !matches!(state[def], State::New) {
                        stack.pop();
                        continue;
                    }
                    state[def] = State::Open;
                }
                let spreads = &self.spreads[def];
                match spreads.list.get(*next) {
                    Some(s) => {
                        *next += 1;
                        stack.extend(s.target.filter(|t| matches!(state[*t], State::New)).map(|t| (t, 0)));
                    }
                    None => {
                        let depth = total(&state, spreads);
                        if depth > MAX_DEPTH {
                            return true;
                        }
                        state[def] = State::Done(depth);
                        stack.pop();
                    }
                }
            }
        }
        self.operation_spreads.iter().any(|s| total(&state, s) > MAX_DEPTH)
    }

    /// The fragments an operation refers to, directly or not, in graphql-go's
    /// order. Marks them in `seen`, and leaves out those already marked.
    /// `spend` is called with the amount of work done and may stop it.
    pub fn reachable(&self, operation: usize, seen: &mut [bool], mut spend: impl FnMut(usize) -> bool) -> Vec<usize> {
        let mut found = Vec::new();
        let mut stack: Vec<&Spreads<'a>> = self.operation_spreads.get(operation).into_iter().collect();
        while let Some(spreads) = stack.pop() {
            if !spend(1 + spreads.list.len()) {
                break;
            }
            for target in spreads.list.iter().filter_map(|s| s.target) {
                if !std::mem::replace(&mut seen[target], true) {
                    found.push(target);
                    stack.push(&self.spreads[target]);
                }
            }
        }
        found
    }
}

/// A depth-first search for fragments that spread themselves.
pub(super) struct CycleSearch<'a> {
    visited: Vec<bool>,
    /// Where in `path` the spreads below a fragment being visited start.
    start: Vec<Option<usize>>,
    path: Vec<&'a FragmentSpread>,
    pub found: bool,
}

impl<'a> CycleSearch<'a> {
    pub fn new(fragments: &Fragments<'a>) -> Self {
        let n = fragments.defs.len();
        Self { visited: vec![false; n], start: vec![None; n], path: Vec::new(), found: false }
    }

    /// Reports every cycle reached from a fragment unless it was visited
    /// before: the spreads that lead around it, the closing one last. Fails
    /// if the chain of spreads gets too long.
    pub fn search(
        &mut self,
        fragments: &Fragments<'a>,
        root: usize,
        mut report: impl FnMut(&[&'a FragmentSpread], &'a FragmentSpread),
    ) -> Result<(), ()> {
        if self.visited[fragments.canonical(root)] {
            return Ok(());
        }
        let mut stack: Vec<(usize, usize)> = Vec::new();
        self.enter(fragments, root, &mut stack);
        while let Some((def, next)) = stack.last_mut() {
            let Some(spread) = fragments.spreads[*def].list.get(*next) else {
                self.start[fragments.canonical(*def)] = None;
                stack.pop();
                if !stack.is_empty() {
                    self.path.pop();
                }
                continue;
            };
            *next += 1;
            let Some(target) = spread.target else { continue };
            if let Some(start) = self.start[target] {
                self.found = true;
                report(&self.path[start..], spread.node);
            } else if !self.visited[target] {
                if self.path.len() == MAX_DEPTH {
                    return Err(());
                }
                self.path.push(spread.node);
                if !self.enter(fragments, target, &mut stack) {
                    self.path.pop();
                }
            }
        }
        Ok(())
    }

    fn enter(&mut self, fragments: &Fragments<'a>, def: usize, stack: &mut Vec<(usize, usize)>) -> bool {
        let name = fragments.canonical(def);
        self.visited[name] = true;
        if fragments.spreads[def].list.is_empty() {
            return false;
        }
        self.start[name] = Some(self.path.len());
        stack.push((def, 0));
        true
    }
}
