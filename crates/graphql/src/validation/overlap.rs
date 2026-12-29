//! OverlappingFieldsCanBeMerged: fields selected under the same response key
//! must be the same field with the same arguments, unless they can never
//! apply to the same object, and must have the same shape in any case.
//!
//! graphql-go compares every pair of such fields, and every pair of fields
//! below them, which takes exponential time on nested duplicates. So this
//! happens in two steps. [`Merger`] merges the selection sets level by level
//! and compares each field to only one other, in roughly linear time. It
//! finds a problem whenever graphql-go would. Only then the document, which
//! is almost certainly invalid, goes through graphql-go's algorithm
//! ([`PairwiseCheck`]), which determines the errors (and overlooks some
//! conflicts: fields against those of a fragment spread within a fragment).
//! Both steps stop when they run out of [`Work`].

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use super::{TooComplex, Work};
use crate::ast::*;
use crate::parser::MAX_DEPTH;
use crate::schema::{Schema, fields_of, is_leaf};
use crate::types::{FieldDef, TypeDef, TypeRef};

const NONE: u32 = u32::MAX;

/// A field as it was visited.
struct Entry<'a> {
    field: &'a Field,
    parent: Option<&'a TypeDef>,
    def: Option<&'a FieldDef>,
    /// The merge set of its selection set, or `NONE`.
    child: u32,
    /// The interned response key; set by [`Merger::intern`].
    key: u32,
    /// The next entry of the same merge set, or `NONE`.
    next: u32,
}

/// What a selection set selects directly or through inline fragments.
struct MergeSet {
    first: u32,
    last: u32,
    /// Indexes of the fragments it spreads.
    fragments: Vec<u32>,
}

/// Collects the selections of the document while it is visited, and then
/// looks for possible conflicts.
#[derive(Default)]
pub(super) struct Merger<'a> {
    entries: Vec<Entry<'a>>,
    sets: Vec<MergeSet>,
    operations: Vec<u32>,
    /// The merge set of each fragment, in the order of the definitions.
    fragments: Vec<u32>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Mode {
    /// The fields may apply to the same object: they must be the same.
    Same,
    /// They cannot, but must still return the same shape.
    Shape,
}

impl<'a> Merger<'a> {
    fn new_set(&mut self) -> u32 {
        self.sets.push(MergeSet { first: NONE, last: NONE, fragments: Vec::new() });
        self.sets.len() as u32 - 1
    }
    pub fn operation(&mut self) -> u32 {
        let set = self.new_set();
        self.operations.push(set);
        set
    }
    pub fn fragment(&mut self) -> u32 {
        let set = self.new_set();
        self.fragments.push(set);
        set
    }
    /// Adds a field to a merge set; returns the set of its own selections.
    pub fn field(&mut self, set: u32, field: &'a Field, parent: Option<&'a TypeDef>, def: Option<&'a FieldDef>) -> u32 {
        let child = if field.selection_set.is_some() { self.new_set() } else { NONE };
        // The meta fields have no definition here, like in graphql-go.
        let def = def.filter(|_| !field.name.value.starts_with("__"));
        let index = self.entries.len() as u32;
        self.entries.push(Entry { field, parent, def, child, key: NONE, next: NONE });
        let set = &mut self.sets[set as usize];
        match set.last {
            NONE => set.first = index,
            last => self.entries[last as usize].next = index,
        }
        set.last = index;
        child
    }
    pub fn spread(&mut self, set: u32, fragment: usize) {
        self.sets[set as usize].fragments.push(fragment as u32);
    }

    /// Gives every response key a number; returns how many there are.
    fn intern(&mut self) -> usize {
        let mut keys: HashMap<&'a str, u32> = HashMap::with_capacity(self.entries.len().min(1024));
        for e in &mut self.entries {
            let next = keys.len() as u32;
            e.key = *keys.entry(e.field.response_key()).or_insert(next);
        }
        keys.len()
    }

    /// Whether there may be a conflict.
    pub fn may_conflict(&mut self, schema: &'a Schema, work: &mut Work) -> Result<bool, TooComplex> {
        let keys = self.intern();
        let mut check = MergeCheck {
            doc: self,
            schema,
            work,
            set_seen: vec![0; self.sets.len()],
            key_seen: vec![(0, 0); keys],
            round: 0,
            covered: vec![false; self.sets.len()],
            done: HashSet::new(),
            done_single: [vec![false; self.sets.len()], vec![false; self.sets.len()]],
            queue: Vec::new(),
        };
        for set in &self.operations {
            check.push_one(Mode::Same, *set);
        }
        if check.run()? {
            return Ok(true);
        }
        // A fragment used by an operation was already checked with it.
        for set in &self.fragments {
            if !check.covered[*set as usize] {
                check.push_one(Mode::Same, *set);
                if check.run()? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

struct MergeCheck<'c, 'a> {
    doc: &'c Merger<'a>,
    schema: &'a Schema,
    work: &'c mut Work,
    /// The round a set / a key (with its group) was last seen in.
    set_seen: Vec<u32>,
    key_seen: Vec<(u32, u32)>,
    round: u32,
    covered: Vec<bool>,
    done: HashSet<(Mode, Vec<u32>)>,
    done_single: [Vec<bool>; 2],
    queue: Vec<(Mode, Group)>,
}

/// Merge sets that end up in the same object.
enum Group {
    One(u32),
    Many(Vec<u32>),
}

impl<'a> MergeCheck<'_, 'a> {
    /// Queues a group unless it is empty or was queued before.
    fn push(&mut self, mode: Mode, mut group: Vec<u32>) {
        group.sort_unstable();
        group.dedup();
        match group.as_slice() {
            [] => {}
            [set] => self.push_one(mode, *set),
            _ => {
                if self.done.insert((mode, group.clone())) {
                    self.queue.push((mode, Group::Many(group)));
                }
            }
        }
    }

    fn push_one(&mut self, mode: Mode, set: u32) {
        let done = &mut self.done_single[usize::from(mode == Mode::Shape)][set as usize];
        if !std::mem::replace(done, true) {
            self.queue.push((mode, Group::One(set)));
        }
    }

    fn run(&mut self) -> Result<bool, TooComplex> {
        while let Some((mode, group)) = self.queue.pop() {
            if self.check(mode, group)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Checks the fields of a group and queues what is below them.
    fn check(&mut self, mode: Mode, group: Group) -> Result<bool, TooComplex> {
        let doc = self.doc;
        self.round += 1;
        // The fields by response key, in order of appearance: the first of
        // each key, and the others.
        let mut fields: Vec<(&Entry<'a>, Vec<&Entry<'a>>)> = Vec::new();
        let mut stack = match group {
            Group::One(set) => vec![set],
            Group::Many(sets) => sets,
        };
        while let Some(id) = stack.pop() {
            if std::mem::replace(&mut self.set_seen[id as usize], self.round) == self.round {
                continue;
            }
            self.covered[id as usize] |= mode == Mode::Same;
            let set = &doc.sets[id as usize];
            self.work.spend(1 + set.fragments.len())?;
            stack.extend(set.fragments.iter().filter_map(|f| doc.fragments.get(*f as usize)));
            let mut next = set.first;
            while let Some(entry) = doc.entries.get(next as usize) {
                self.work.spend(1)?;
                next = entry.next;
                let seen = &mut self.key_seen[entry.key as usize];
                if seen.0 == self.round {
                    fields[seen.1 as usize].1.push(entry);
                } else {
                    *seen = (self.round, fields.len() as u32);
                    fields.push((entry, Vec::new()));
                }
            }
        }
        for (first, mut same_key) in fields {
            if same_key.is_empty() {
                if first.child != NONE {
                    self.push_one(mode, first.child);
                }
                continue;
            }
            same_key.push(first);
            let shape = same_key.iter().find_map(|e| e.def);
            if let Some(shape) = shape
                && same_key.iter().any(|e| e.def.is_some_and(|d| types_conflict(self.schema, &shape.ty, &d.ty)))
            {
                return Ok(true);
            }
            if mode == Mode::Same {
                // Fields of different object types never meet; those of any
                // other type meet all.
                let mut common: Vec<&Entry<'a>> = Vec::new();
                let mut by_object: Vec<Vec<&Entry<'a>>> = Vec::new();
                let mut object_index: HashMap<*const TypeDef, usize> = HashMap::new();
                for e in &same_key {
                    match e.parent {
                        Some(p @ TypeDef::Object(_)) => {
                            let i = *object_index.entry(p).or_insert(by_object.len());
                            if i == by_object.len() {
                                by_object.push(Vec::new());
                            }
                            by_object[i].push(e);
                        }
                        _ => common.push(e),
                    }
                }
                if self.differ(&common)? {
                    return Ok(true);
                }
                let exclusive = by_object.len() > 1;
                if by_object.is_empty() {
                    self.push(Mode::Same, children(&common).collect());
                }
                for own in &by_object {
                    self.work.spend(common.len())?;
                    if self.differ(own)? {
                        return Ok(true);
                    }
                    if let (Some(a), Some(b)) = (common.first(), own.first())
                        && self.differ(&[a, b])?
                    {
                        return Ok(true);
                    }
                    self.push(Mode::Same, children(&common).chain(children(own)).collect());
                }
                if !exclusive {
                    continue;
                }
            }
            self.push(Mode::Shape, children(&same_key).collect());
        }
        Ok(false)
    }

    /// Whether any field differs from the first in its name or arguments.
    fn differ(&mut self, fields: &[&Entry<'a>]) -> Result<bool, TooComplex> {
        let Some((first, rest)) = fields.split_first() else { return Ok(false) };
        for e in rest {
            self.work.spend(1 + e.field.arguments.len())?;
            // With repeated argument names the comparison is not symmetric,
            // so one field cannot stand for all.
            if e.field.name.value != first.field.name.value
                || repeats_argument(&first.field.arguments)
                || !same_arguments(&first.field.arguments, &e.field.arguments)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn children<'e>(fields: &'e [&Entry<'_>]) -> impl Iterator<Item = u32> + 'e {
    fields.iter().map(|e| e.child).filter(|c| *c != NONE)
}

fn repeats_argument(args: &[Argument]) -> bool {
    match args.len() {
        0 | 1 => false,
        2..=8 => args.iter().enumerate().any(|(i, a)| args[..i].iter().any(|b| b.name.value == a.name.value)),
        _ => args.iter().map(|a| &a.name.value).collect::<HashSet<_>>().len() < args.len(),
    }
}

/// Whether both have the same arguments, in any order.
fn same_arguments(a: &[Argument], b: &[Argument]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    if a.len() <= 8 {
        return a
            .iter()
            .all(|x| b.iter().find(|y| x.name.value == y.name.value).is_some_and(|y| same_value(&x.value, &y.value)));
    }
    let mut by_name: HashMap<&str, &ValueNode> = HashMap::with_capacity(b.len());
    for y in b {
        by_name.entry(&y.name.value).or_insert(&y.value);
    }
    a.iter().all(|x| by_name.get(&*x.name.value).is_some_and(|y| same_value(&x.value, y)))
}

/// Whether both print the same.
fn same_value(a: &ValueNode, b: &ValueNode) -> bool {
    use ValueKind::*;
    match (&a.kind, &b.kind) {
        (Variable(a), Variable(b)) => a.value == b.value,
        (Int(a), Int(b)) | (Float(a), Float(b)) | (String(a), String(b)) | (Enum(a), Enum(b)) => a == b,
        (Boolean(a), Boolean(b)) => a == b,
        (Null, Null) => true,
        (List(a), List(b)) => a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_value(a, b)),
        (Object(a), Object(b)) => {
            a.len() == b.len()
                && a.iter().zip(b).all(|(a, b)| a.name.value == b.name.value && same_value(&a.value, &b.value))
        }
        _ => false,
    }
}

/// Two types conflict if both could not apply to a value simultaneously.
/// Composite types never do, as their fields are compared themselves.
fn types_conflict(schema: &Schema, a: &TypeRef, b: &TypeRef) -> bool {
    match (a, b) {
        (TypeRef::List(a), TypeRef::List(b)) | (TypeRef::NonNull(a), TypeRef::NonNull(b)) => {
            types_conflict(schema, a, b)
        }
        (TypeRef::Named(a), TypeRef::Named(b)) => {
            let leaf = |n: &str| schema.get_type(n).is_some_and(is_leaf);
            a != b && (leaf(a) || leaf(b))
        }
        _ => true,
    }
}

/// Why two fields conflict.
enum Reason<'a> {
    Names(&'a str, &'a str),
    Arguments,
    Types(&'a TypeRef, &'a TypeRef),
    Below(Vec<Conflict<'a>>),
}

struct Conflict<'a> {
    key: &'a str,
    reason: Reason<'a>,
    left: Vec<Loc>,
    right: Vec<Loc>,
}

impl Conflict<'_> {
    /// Appends the reason; stops when the message gets longer than `limit`.
    fn write_reason(&self, out: &mut String, limit: usize) {
        match &self.reason {
            Reason::Names(a, b) => {
                for s in [a, " and ", b, " are different fields"] {
                    out.push_str(s);
                }
            }
            Reason::Arguments => out.push_str("they have differing arguments"),
            Reason::Types(a, b) => out.push_str(&format!("they return conflicting types {a} and {b}")),
            Reason::Below(conflicts) => {
                for (i, c) in conflicts.iter().enumerate() {
                    if out.len() > limit {
                        return;
                    }
                    if i > 0 {
                        out.push_str(" and ");
                    }
                    for s in ["subfields \"", c.key, "\" conflict because "] {
                        out.push_str(s);
                    }
                    c.write_reason(out, limit);
                }
            }
        }
    }
}

/// A conflict to report.
pub(super) struct Report {
    pub message: String,
    pub nodes: Vec<Loc>,
}

struct Pair<'a> {
    parent: Option<&'a TypeDef>,
    field: &'a Field,
    def: Option<&'a FieldDef>,
}

/// The fields and fragment names of a selection set.
struct Selected<'a> {
    /// By response key, in order of appearance.
    fields: Vec<(&'a str, Vec<Pair<'a>>)>,
    index: HashMap<&'a str, usize>,
    fragments: Vec<&'a str>,
}

type Conflicts<'a> = Vec<Conflict<'a>>;
type Step = Result<(), TooComplex>;

/// graphql-go's algorithm. The comments with letters refer to its
/// description of the steps.
pub(super) struct PairwiseCheck<'c, 'a> {
    schema: &'a Schema,
    fragment: &'c dyn Fn(&str) -> Option<&'a FragmentDefinition>,
    work: &'c mut Work,
    /// Fragments already compared to each other, and whether that was only
    /// as mutually exclusive.
    compared: HashMap<(&'a str, &'a str), bool>,
    cache: HashMap<*const SelectionSet, Rc<Selected<'a>>>,
    depth: usize,
}

impl<'c, 'a> PairwiseCheck<'c, 'a> {
    pub fn new(
        schema: &'a Schema,
        fragment: &'c dyn Fn(&str) -> Option<&'a FragmentDefinition>,
        work: &'c mut Work,
    ) -> Self {
        Self { schema, fragment, work, compared: HashMap::new(), cache: HashMap::new(), depth: 0 }
    }

    /// All conflicts within a selection set, including those found by
    /// spreading fragments.
    pub fn within(
        &mut self,
        parent: Option<&'a TypeDef>,
        set: &'a SelectionSet,
        max_message: usize,
    ) -> Result<Vec<Report>, TooComplex> {
        self.depth = 0;
        let mut found = Vec::new();
        let selected = self.selected(parent, set)?;
        // (A)
        for (key, fields) in &selected.fields {
            for (i, a) in fields.iter().enumerate() {
                for b in &fields[i + 1..] {
                    found.extend(self.conflict(false, key, a, b)?);
                }
            }
        }
        for (i, name) in selected.fragments.iter().enumerate() {
            // (B)
            self.fields_and_fragment(&mut found, false, &selected, name)?;
            // (C)
            for other in &selected.fragments[i + 1..] {
                self.fragments(&mut found, false, name, other)?;
            }
        }
        let report = |c: Conflict<'a>| {
            let mut message = format!("Fields \"{}\" conflict because ", c.key);
            c.write_reason(&mut message, max_message);
            message.push_str(". Use different aliases on the fields to fetch both if this was intentional.");
            let mut nodes = c.left;
            nodes.extend(c.right);
            Report { message, nodes }
        };
        Ok(found.into_iter().map(report).collect())
    }

    /// Bounds the recursion, which does not end by itself when a fragment is
    /// spread within itself (that crashes graphql-go).
    fn descend(&mut self) -> Step {
        self.depth += 1;
        if self.depth > MAX_DEPTH { Err(TooComplex) } else { Ok(()) }
    }

    fn fields_and_fragment(
        &mut self,
        found: &mut Conflicts<'a>,
        exclusive: bool,
        selected: &Selected<'a>,
        name: &'a str,
    ) -> Step {
        let Some(fragment) = (self.fragment)(name) else { return Ok(()) };
        self.descend()?;
        let inner = self.selected_by_fragment(fragment)?;
        // (D)
        self.between(found, exclusive, selected, &inner)?;
        // (E) graphql-go compares the fragment, not the original fields, to
        // the fragments spread in it.
        for name in &inner.fragments {
            self.fields_and_fragment(found, exclusive, &inner, name)?;
        }
        self.depth -= 1;
        Ok(())
    }

    fn fragments(&mut self, found: &mut Conflicts<'a>, exclusive: bool, a: &'a str, b: &'a str) -> Step {
        let (Some(fragment_a), Some(fragment_b)) = ((self.fragment)(a), (self.fragment)(b)) else { return Ok(()) };
        if a == b {
            return Ok(());
        }
        // Having been compared as not exclusive covers both.
        if self.compared.get(&(a, b)).is_some_and(|only_exclusive| exclusive || !only_exclusive) {
            return Ok(());
        }
        self.compared.insert((a, b), exclusive);
        self.compared.insert((b, a), exclusive);
        self.descend()?;
        let selected_a = self.selected_by_fragment(fragment_a)?;
        let selected_b = self.selected_by_fragment(fragment_b)?;
        // (F)
        self.between(found, exclusive, &selected_a, &selected_b)?;
        // (G)
        for inner in &selected_b.fragments {
            self.fragments(found, exclusive, a, inner)?;
        }
        for inner in &selected_a.fragments {
            self.fragments(found, exclusive, inner, b)?;
        }
        self.depth -= 1;
        Ok(())
    }

    fn between(&mut self, found: &mut Conflicts<'a>, exclusive: bool, a: &Selected<'a>, b: &Selected<'a>) -> Step {
        for (key, fields_a) in &a.fields {
            self.work.spend(1)?;
            let Some(fields_b) = b.index.get(key).and_then(|i| b.fields.get(*i)) else { continue };
            for x in fields_a {
                for y in &fields_b.1 {
                    found.extend(self.conflict(exclusive, key, x, y)?);
                }
            }
        }
        Ok(())
    }

    fn conflict(
        &mut self,
        exclusive: bool,
        key: &'a str,
        a: &Pair<'a>,
        b: &Pair<'a>,
    ) -> Result<Option<Conflict<'a>>, TooComplex> {
        self.work.spend(1 + a.field.arguments.len())?;
        // Two different object types never apply to the same object.
        // Interfaces and unions might, if not in this version of the schema.
        let exclusive = exclusive
            || matches!((a.parent, b.parent), (Some(x @ TypeDef::Object(_)), Some(y @ TypeDef::Object(_)))
                if !std::ptr::eq(x, y));
        let found = |reason| Ok(Some(Conflict { key, reason, left: vec![a.field.loc], right: vec![b.field.loc] }));
        if !exclusive {
            let (x, y) = (&a.field.name.value, &b.field.name.value);
            if x != y {
                return found(Reason::Names(x, y));
            }
            if !same_arguments(&a.field.arguments, &b.field.arguments) {
                return found(Reason::Arguments);
            }
        }
        if let (Some(x), Some(y)) = (a.def, b.def)
            && types_conflict(self.schema, &x.ty, &y.ty)
        {
            return found(Reason::Types(&x.ty, &y.ty));
        }
        let (Some(set_a), Some(set_b)) = (&a.field.selection_set, &b.field.selection_set) else { return Ok(None) };

        self.descend()?;
        let schema = self.schema;
        let type_of = |def: Option<&'a FieldDef>| def.and_then(|d| schema.get_type(d.ty.base()));
        let selected_a = self.selected(type_of(a.def), set_a)?;
        let selected_b = self.selected(type_of(b.def), set_b)?;
        let mut below = Vec::new();
        // (H)
        self.between(&mut below, exclusive, &selected_a, &selected_b)?;
        // (I)
        for name in &selected_b.fragments {
            self.fields_and_fragment(&mut below, exclusive, &selected_a, name)?;
        }
        for name in &selected_a.fragments {
            self.fields_and_fragment(&mut below, exclusive, &selected_b, name)?;
        }
        // (J)
        for x in &selected_a.fragments {
            for y in &selected_b.fragments {
                self.work.spend(1)?;
                self.fragments(&mut below, exclusive, x, y)?;
            }
        }
        self.depth -= 1;
        if below.is_empty() {
            return Ok(None);
        }
        let (mut left, mut right) = (vec![a.field.loc], vec![b.field.loc]);
        for c in &mut below {
            self.work.spend(c.left.len() + c.right.len())?;
            left.append(&mut c.left);
            right.append(&mut c.right);
        }
        Ok(Some(Conflict { key, reason: Reason::Below(below), left, right }))
    }

    fn selected_by_fragment(&mut self, f: &'a FragmentDefinition) -> Result<Rc<Selected<'a>>, TooComplex> {
        self.selected(self.schema.get_type(&f.type_condition.name.value), &f.selection_set)
    }

    fn selected(&mut self, parent: Option<&'a TypeDef>, set: &'a SelectionSet) -> Result<Rc<Selected<'a>>, TooComplex> {
        if let Some(known) = self.cache.get(&std::ptr::from_ref(set)) {
            return Ok(known.clone());
        }
        let mut out = Selected { fields: Vec::new(), index: HashMap::new(), fragments: Vec::new() };
        let mut names = HashSet::new();
        self.collect(parent, set, &mut out, &mut names)?;
        let out = Rc::new(out);
        self.cache.insert(set, out.clone());
        Ok(out)
    }

    fn collect(
        &mut self,
        parent: Option<&'a TypeDef>,
        set: &'a SelectionSet,
        out: &mut Selected<'a>,
        names: &mut HashSet<&'a str>,
    ) -> Step {
        for s in &set.selections {
            self.work.spend(1)?;
            match s {
                Selection::Field(field) => {
                    let def = parent.and_then(fields_of).and_then(|f| f.get(&field.name.value));
                    let key: &'a str = field.response_key();
                    let i = *out.index.entry(key).or_insert_with(|| {
                        out.fields.push((key, Vec::new()));
                        out.fields.len() - 1
                    });
                    out.fields[i].1.push(Pair { parent, field, def });
                }
                Selection::FragmentSpread(s) => {
                    if names.insert(&s.name.value) {
                        out.fragments.push(&s.name.value);
                    }
                }
                Selection::InlineFragment(f) => {
                    let inner = match &f.type_condition {
                        Some(t) => self.schema.get_type(&t.name.value),
                        None => parent,
                    };
                    self.collect(inner, &f.selection_set, out, names)?;
                }
            }
        }
        Ok(())
    }
}
