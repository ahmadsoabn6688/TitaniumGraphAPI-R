//! Decodes a node tree into typed values, collecting every type error.

use std::collections::{BTreeMap, HashSet};
use std::fmt;

use base64::Engine;

use super::SyntaxError;
use super::node::{Document, NodeId, NodeKind};
use super::resolve::{BINARY_TAG, MAP_TAG, MERGE_TAG, NULL_TAG, SEQ_TAG, Scalar, resolve};

/// An error that ends decoding at once.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Fatal(pub String);

impl From<SyntaxError> for Fatal {
    fn from(err: SyntaxError) -> Self {
        Fatal(err.to_string())
    }
}

/// Why a value could not be decoded.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum DecodeError {
    /// Values that do not fit their type, unknown and duplicate keys: one
    /// entry each.
    Types(Vec<String>),
    Fatal(String),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::Types(errors) => write!(f, "yaml: unmarshal errors:\n  {}", errors.join("\n  ")),
            DecodeError::Fatal(message) => f.write_str(message),
        }
    }
}

/// A type YAML decodes into.
pub(crate) trait Target {
    /// The type's name in error messages.
    fn go_type() -> String;

    /// Decodes a node that is not an alias. `false`: the value does not count
    /// (null for a plain value, or an error was recorded).
    fn decode(&mut self, d: &mut Decoder<'_>, node: NodeId) -> Result<bool, Fatal>;
}

/// A struct whose fields are mapping keys.
pub(crate) trait Fields {
    const GO_TYPE: &'static str;

    fn has_field(key: &str) -> bool;

    fn decode_field(&mut self, key: &str, node: NodeId, d: &mut Decoder<'_>) -> Result<(), Fatal>;
}

/// Implements [`Fields`]: YAML key => field.
macro_rules! yaml_fields {
    ($ty:ty, $name:literal { $($key:literal => $field:ident),* $(,)? }) => {
        impl $crate::yaml::Fields for $ty {
            const GO_TYPE: &'static str = $name;

            fn has_field(key: &str) -> bool {
                matches!(key, $($key)|*)
            }

            fn decode_field(
                &mut self,
                key: &str,
                node: $crate::yaml::NodeId,
                d: &mut $crate::yaml::Decoder<'_>,
            ) -> Result<(), $crate::yaml::Fatal> {
                match key {
                    $($key => d.unmarshal(node, &mut self.$field).map(drop),)*
                    _ => Ok(()),
                }
            }
        }

        #[cfg(test)]
        impl $crate::parity_tests::Dump for $ty {
            fn dump(&self) -> serde_json::Value {
                let mut map = serde_json::Map::new();
                $(map.insert($key.into(), $crate::parity_tests::Dump::dump(&self.$field));)*
                map.into()
            }
        }
    };
}

/// Implements [`Fields`] and [`Target`] for a struct written as a mapping.
macro_rules! yaml_struct {
    ($ty:ty, $name:literal { $($fields:tt)* }) => {
        $crate::yaml::yaml_fields!($ty, $name { $($fields)* });

        impl $crate::yaml::Target for $ty {
            fn go_type() -> String {
                $name.into()
            }

            fn decode(
                &mut self,
                d: &mut $crate::yaml::Decoder<'_>,
                node: $crate::yaml::NodeId,
            ) -> Result<bool, $crate::yaml::Fatal> {
                d.decode_fields(node, self)
            }
        }
    };
}

/// Implements [`Fields`] and [`Target`] for a struct that may also be written
/// as a bare string, the value of one field.
macro_rules! yaml_shorthand {
    ($ty:ty, $name:literal, $short:ident { $($fields:tt)* }) => {
        $crate::yaml::yaml_fields!($ty, "config.raw" { $($fields)* });

        impl $crate::yaml::Target for $ty {
            fn go_type() -> String {
                $name.into()
            }

            fn decode(
                &mut self,
                d: &mut $crate::yaml::Decoder<'_>,
                node: $crate::yaml::NodeId,
            ) -> Result<bool, $crate::yaml::Fatal> {
                let mut value = Self::default();
                let result = if d.is_scalar(node) {
                    d.nested(|d| d.unmarshal(node, &mut value.$short))
                } else {
                    d.nested(|d| d.unmarshal_fields(node, &mut value))
                };
                d.adopt(result.map(|()| value), self)
            }
        }
    };
}

pub(crate) use {yaml_fields, yaml_shorthand, yaml_struct};

/// Bounds chains of merges ("<<"), the only recursion a document controls.
const MAX_MERGE_DEPTH: usize = 200;

pub(crate) struct Decoder<'a> {
    doc: &'a Document,
    /// Whether an unknown key is an error.
    known_fields: bool,
    errors: Vec<String>,
    /// The unknown keys that were let through.
    warnings: Vec<String>,
    /// The keys (and `[n]` for list items) down to the current node.
    path: Vec<String>,
    /// The aliases being followed.
    aliases: HashSet<NodeId>,
    decode_count: usize,
    alias_count: usize,
    alias_depth: usize,
    merge_depth: usize,
    /// While merging: the keys already set, which a merge does not override.
    merged_keys: Option<HashSet<String>>,
}

/// Decodes the first document of the input; unknown keys are errors. Those in
/// types with a custom YAML form are only ignored; they are returned, one
/// warning each.
pub(crate) fn decode_known_fields<T: Target>(raw: &[u8], out: &mut T) -> Result<Vec<String>, DecodeError> {
    let doc = match Document::parse(raw) {
        Ok(Some(doc)) => doc,
        Ok(None) => return Err(DecodeError::Fatal("EOF".into())),
        Err(err) => return Err(DecodeError::Fatal(err.to_string())),
    };
    let mut d = Decoder::new(&doc, true, Vec::new());
    d.run(|d| d.unmarshal(doc.root(), out))?;
    Ok(d.warnings)
}

impl<'a> Decoder<'a> {
    fn new(doc: &'a Document, known_fields: bool, path: Vec<String>) -> Self {
        Decoder {
            doc,
            known_fields,
            errors: Vec::new(),
            warnings: Vec::new(),
            path,
            aliases: HashSet::new(),
            decode_count: 0,
            alias_count: 0,
            alias_depth: 0,
            merge_depth: 0,
            merged_keys: None,
        }
    }

    fn run(&mut self, f: impl FnOnce(&mut Self) -> Result<bool, Fatal>) -> Result<(), DecodeError> {
        match f(self) {
            Err(Fatal(message)) => Err(DecodeError::Fatal(message)),
            Ok(_) if self.errors.is_empty() => Ok(()),
            Ok(_) => Err(DecodeError::Types(std::mem::take(&mut self.errors))),
        }
    }

    /// Runs `f` with a fresh decoder, as types with a custom YAML form do.
    /// It does not reject unknown keys, only the plain sections are strict,
    /// but warns about them.
    pub(crate) fn nested(
        &mut self,
        f: impl FnOnce(&mut Decoder<'a>) -> Result<bool, Fatal>,
    ) -> Result<(), DecodeError> {
        let mut d = Decoder::new(self.doc, false, std::mem::take(&mut self.path));
        let result = d.run(f);
        self.path = d.path;
        self.warnings.append(&mut d.warnings);
        result
    }

    /// Runs `f` one step further down the path.
    fn below<R>(&mut self, step: String, f: impl FnOnce(&mut Self) -> R) -> R {
        self.path.push(step);
        let result = f(self);
        self.path.pop();
        result
    }

    fn warn_unknown_key(&mut self, line: usize, key: &str) {
        let at = self.path.join(".").replace(".[", "[");
        let key = crate::gofmt::quote(key);
        self.warnings.push(format!("line {line}: unknown key {key} in {at} is ignored"));
    }

    /// Stores the result of a nested decoding, or takes over its errors.
    pub(crate) fn adopt<T>(&mut self, result: Result<T, DecodeError>, out: &mut T) -> Result<bool, Fatal> {
        match result {
            Ok(value) => {
                *out = value;
                Ok(true)
            }
            Err(DecodeError::Types(mut errors)) => {
                self.errors.append(&mut errors);
                Ok(false)
            }
            Err(DecodeError::Fatal(message)) => Err(Fatal(message)),
        }
    }

    // --- nodes ---

    pub(crate) fn kind(&self, node: NodeId) -> NodeKind {
        self.doc.node(node).kind
    }

    pub(crate) fn is_scalar(&self, node: NodeId) -> bool {
        self.kind(node) == NodeKind::Scalar
    }

    /// A scalar's text as written (unquoted).
    pub(crate) fn text(&self, node: NodeId) -> &'a str {
        &self.doc.node(node).value
    }

    /// The keys and values of a mapping.
    pub(crate) fn entries(&self, node: NodeId) -> Vec<(NodeId, NodeId)> {
        self.doc.node(node).children.as_chunks::<2>().0.iter().map(|[k, v]| (*k, *v)).collect()
    }

    /// The node itself, or what an alias refers to.
    fn target(&self, node: NodeId) -> NodeId {
        let n = self.doc.node(node);
        match (n.kind, n.children.first()) {
            (NodeKind::Alias, Some(target)) => *target,
            _ => node,
        }
    }

    fn is_null(&self, node: NodeId) -> bool {
        self.doc.node(self.target(node)).tag == NULL_TAG
    }

    fn is_merge(&self, node: NodeId) -> bool {
        let n = self.doc.node(node);
        n.kind == NodeKind::Scalar && n.value == "<<" && n.tag == MERGE_TAG
    }

    fn scalar(&self, node: NodeId) -> Result<Scalar, Fatal> {
        let n = self.doc.node(node);
        Ok(resolve(&n.tag, &n.value)?.1)
    }

    /// The bytes of a `!!binary` scalar.
    fn binary(&self, node: NodeId) -> Result<Vec<u8>, Fatal> {
        let mut text = self.text(node).to_owned();
        text.retain(|c| !matches!(c, '\r' | '\n'));
        base64::engine::general_purpose::STANDARD
            .decode(text)
            .map_err(|_| Fatal("yaml: !!binary value contains invalid base64 data".into()))
    }

    /// Records that a node does not fit a type.
    fn mismatch(&mut self, node: NodeId, go_type: &str) -> Result<bool, Fatal> {
        let n = self.doc.node(node);
        // Duplicate keys come first: they are checked for every mapping.
        if n.kind == NodeKind::Mapping && !self.check_unique_keys(node) {
            return Ok(false);
        }
        if n.kind == NodeKind::Scalar && n.tag == BINARY_TAG {
            self.binary(node)?;
        }
        let value = match (n.tag.as_str(), n.value.len()) {
            (SEQ_TAG | MAP_TAG, _) => String::new(),
            (_, 0..=10) => format!(" `{}`", n.value),
            _ => format!(" `{}...`", String::from_utf8_lossy(&n.value.as_bytes()[..7])),
        };
        self.errors.push(format!("line {}: cannot unmarshal {}{value} into {go_type}", n.line, n.tag));
        Ok(false)
    }

    /// Records every key a mapping defines twice.
    fn check_unique_keys(&mut self, node: NodeId) -> bool {
        let doc = self.doc;
        let keys: Vec<_> = self.entries(node).into_iter().map(|(k, _)| doc.node(k)).collect();
        let mut seen = HashSet::new();
        if keys.iter().all(|k| seen.insert((k.kind as u8, k.value.as_str()))) {
            return true;
        }
        for (i, first) in keys.iter().enumerate() {
            for key in keys.iter().skip(i + 1).filter(|k| k.kind == first.kind && k.value == first.value) {
                let name = crate::gofmt::quote(&key.value);
                self.errors
                    .push(format!("line {}: mapping key {name} already defined at line {}", key.line, first.line));
            }
        }
        false
    }

    // --- decoding ---

    /// Decodes a node into `out`; `false` when it leaves no value.
    pub(crate) fn unmarshal<T: Target>(&mut self, node: NodeId, out: &mut T) -> Result<bool, Fatal> {
        self.enter(node, &mut |d, node| out.decode(d, node))
    }

    /// Decodes a mapping into a struct, whatever other YAML forms it has.
    pub(crate) fn unmarshal_fields<T: Fields>(&mut self, node: NodeId, out: &mut T) -> Result<bool, Fatal> {
        self.enter(node, &mut |d, node| d.decode_fields(node, out))
    }

    /// Runs `f` on a node or on what an alias refers to, and stops documents
    /// that explode through aliases.
    fn enter(
        &mut self,
        node: NodeId,
        f: &mut dyn FnMut(&mut Self, NodeId) -> Result<bool, Fatal>,
    ) -> Result<bool, Fatal> {
        self.decode_count += 1;
        if self.alias_depth > 0 {
            self.alias_count += 1;
        }
        if self.alias_count > 100
            && self.decode_count > 1000
            && self.alias_count as f64 / self.decode_count as f64 > allowed_alias_ratio(self.decode_count)
        {
            return Err(Fatal("yaml: document contains excessive aliasing".into()));
        }
        if self.kind(node) != NodeKind::Alias {
            return f(self, node);
        }
        if !self.aliases.insert(node) {
            return Err(Fatal(format!("yaml: anchor '{}' value contains itself", self.text(node))));
        }
        self.alias_depth += 1;
        let result = self.enter(self.target(node), f);
        self.alias_depth -= 1;
        self.aliases.remove(&node);
        result
    }

    /// Decodes a mapping node into a struct.
    pub(crate) fn decode_fields<T: Fields>(&mut self, node: NodeId, out: &mut T) -> Result<bool, Fatal> {
        match self.kind(node) {
            NodeKind::Mapping => {}
            NodeKind::Scalar if self.scalar(node)? == Scalar::Null => return Ok(false),
            _ => return self.mismatch(node, T::GO_TYPE),
        }
        if !self.check_unique_keys(node) {
            return Ok(false);
        }
        let mut merged = self.merged_keys.take();
        let mut merge = None;
        let mut done: HashSet<String> = HashSet::new();
        for (key, value) in self.entries(node) {
            if self.is_merge(key) {
                merge = Some(value);
                continue;
            }
            let mut name = String::new();
            if !self.unmarshal(key, &mut name)? || merged.as_mut().is_some_and(|m| !m.insert(name.clone())) {
                continue;
            }
            let line = self.doc.node(key).line;
            if !T::has_field(&name) {
                if self.known_fields {
                    self.errors.push(format!("line {line}: field {name} not found in type {}", T::GO_TYPE));
                } else {
                    self.warn_unknown_key(line, &name);
                }
            } else if !done.insert(name.clone()) {
                self.errors.push(format!("line {line}: field {name} already set in type {}", T::GO_TYPE));
            } else {
                self.below(name.clone(), |d| out.decode_field(&name, value, d))?;
            }
        }
        self.merged_keys = merged;
        if let Some(merge) = merge {
            self.merge(node, merge, &mut |d, node| d.decode_fields(node, out))?;
        }
        Ok(true)
    }

    fn decode_map<V: Target + Default>(&mut self, node: NodeId, out: &mut BTreeMap<String, V>) -> Result<bool, Fatal> {
        if !self.check_unique_keys(node) {
            return Ok(false);
        }
        let mut merged = self.merged_keys.take();
        let mut merge = None;
        for (key, value) in self.entries(node) {
            if self.is_merge(key) {
                merge = Some(value);
                continue;
            }
            let mut name = String::new();
            if !self.unmarshal(key, &mut name)? || merged.as_mut().is_some_and(|m| !m.insert(name.clone())) {
                continue;
            }
            let mut decoded = V::default();
            if self.below(name.clone(), |d| d.unmarshal(value, &mut decoded))?
                || (self.is_null(value) && !out.contains_key(&name))
            {
                out.insert(name, decoded);
            }
        }
        self.merged_keys = merged;
        if let Some(merge) = merge {
            self.merge(node, merge, &mut |d, node| {
                if d.kind(node) == NodeKind::Mapping { d.decode_map(node, out) } else { Ok(false) }
            })?;
        }
        Ok(true)
    }

    /// Applies the value of a "<<" key: a mapping or a list of mappings whose
    /// entries count unless the parent (or an earlier mapping) has the key.
    fn merge(
        &mut self,
        parent: NodeId,
        merge: NodeId,
        f: &mut dyn FnMut(&mut Self, NodeId) -> Result<bool, Fatal>,
    ) -> Result<(), Fatal> {
        self.merge_depth += 1;
        if self.merge_depth > MAX_MERGE_DEPTH {
            return Err(Fatal(format!("yaml: exceeded max depth of {MAX_MERGE_DEPTH}")));
        }
        // An outer merge shares its keys with the merges inside it.
        let outermost = self.merged_keys.is_none();
        if outermost {
            let mut keys = HashSet::new();
            for (key, _) in self.entries(parent) {
                let key = self.target(key);
                // Only keys that are text by themselves shadow: a key like
                // 1 is a number here and does not.
                if self.is_scalar(key) && self.scalar(key)? == Scalar::Str {
                    let mut name = String::new();
                    self.unmarshal(key, &mut name)?;
                    keys.insert(name);
                }
            }
            self.merged_keys = Some(keys);
        }
        let sources = match self.kind(merge) {
            NodeKind::Sequence => self.doc.node(merge).children.clone(),
            _ => vec![merge],
        };
        for source in sources {
            if self.kind(self.target(source)) != NodeKind::Mapping {
                return Err(Fatal("yaml: map merge requires map or sequence of maps as the value".into()));
            }
            self.enter(source, f)?;
        }
        if outermost {
            self.merged_keys = None;
        }
        self.merge_depth -= 1;
        Ok(())
    }
}

/// How much of the decoding may come from aliases: 99% for small and medium
/// documents, down to 10% for very large ones.
fn allowed_alias_ratio(decode_count: usize) -> f64 {
    const LOW: f64 = 400_000.0;
    const HIGH: f64 = 4_000_000.0;
    let count = decode_count as f64;
    if count <= LOW {
        0.99
    } else if count >= HIGH {
        0.10
    } else {
        0.99 - 0.89 * ((count - LOW) / (HIGH - LOW))
    }
}

impl Target for String {
    fn go_type() -> String {
        "string".into()
    }

    fn decode(&mut self, d: &mut Decoder<'_>, node: NodeId) -> Result<bool, Fatal> {
        if !d.is_scalar(node) {
            return d.mismatch(node, "string");
        }
        if d.scalar(node)? == Scalar::Null {
            return Ok(false);
        }
        *self = if d.doc.node(node).tag == BINARY_TAG {
            // Strings here are text; silently changing the bytes of, say, a
            // secret would be worse than an error.
            String::from_utf8(d.binary(node)?)
                .map_err(|_| Fatal("yaml: !!binary value is not valid UTF-8 text".into()))?
        } else {
            d.text(node).to_owned()
        };
        Ok(true)
    }
}

impl Target for bool {
    fn go_type() -> String {
        "bool".into()
    }

    /// Takes the YAML 1.1 words too: y, yes, on, n, no, off.
    fn decode(&mut self, d: &mut Decoder<'_>, node: NodeId) -> Result<bool, Fatal> {
        if d.is_scalar(node) {
            *self = match (d.scalar(node)?, d.text(node)) {
                (Scalar::Null, _) => return Ok(false),
                (Scalar::Bool(b), _) => b,
                (Scalar::Str, "y" | "Y" | "yes" | "Yes" | "YES" | "on" | "On" | "ON") => true,
                (Scalar::Str, "n" | "N" | "no" | "No" | "NO" | "off" | "Off" | "OFF") => false,
                _ => return d.mismatch(node, "bool"),
            };
            return Ok(true);
        }
        d.mismatch(node, "bool")
    }
}

impl Target for i64 {
    fn go_type() -> String {
        "int".into()
    }

    /// Takes whole and fractional numbers (cut to whole ones).
    fn decode(&mut self, d: &mut Decoder<'_>, node: NodeId) -> Result<bool, Fatal> {
        const LIMIT: f64 = 9_223_372_036_854_775_808.0; // 2^63
        if d.is_scalar(node) {
            *self = match d.scalar(node)? {
                Scalar::Null => return Ok(false),
                Scalar::Int(v) => v,
                Scalar::Float(v) if v < LIMIT => v as i64,
                Scalar::Float(v) if v == LIMIT => i64::MIN,
                _ => return d.mismatch(node, "int"),
            };
            return Ok(true);
        }
        d.mismatch(node, "int")
    }
}

/// An optional value: null leaves it out.
impl<T: Target + Default> Target for Option<T> {
    fn go_type() -> String {
        format!("*{}", T::go_type())
    }

    fn decode(&mut self, d: &mut Decoder<'_>, node: NodeId) -> Result<bool, Fatal> {
        if !d.is_null(node) {
            return self.get_or_insert_with(T::default).decode(d, node);
        }
        if !d.is_scalar(node) {
            return d.mismatch(node, &Self::go_type());
        }
        d.scalar(node)?;
        *self = None;
        Ok(true)
    }
}

impl<T: Target + Default> Target for Vec<T> {
    fn go_type() -> String {
        format!("[]{}", T::go_type())
    }

    fn decode(&mut self, d: &mut Decoder<'_>, node: NodeId) -> Result<bool, Fatal> {
        match d.kind(node) {
            NodeKind::Sequence => {}
            NodeKind::Scalar if d.scalar(node)? == Scalar::Null => {
                self.clear();
                return Ok(true);
            }
            _ => return d.mismatch(node, &Self::go_type()),
        }
        self.clear();
        for (i, item) in d.doc.node(node).children.iter().enumerate() {
            let mut decoded = T::default();
            if d.below(format!("[{i}]"), |d| d.unmarshal(*item, &mut decoded))? {
                self.push(decoded);
            }
        }
        Ok(true)
    }
}

impl<V: Target + Default> Target for BTreeMap<String, V> {
    fn go_type() -> String {
        format!("map[string]{}", V::go_type())
    }

    fn decode(&mut self, d: &mut Decoder<'_>, node: NodeId) -> Result<bool, Fatal> {
        match d.kind(node) {
            NodeKind::Mapping => d.decode_map(node, self),
            NodeKind::Scalar if d.scalar(node)? == Scalar::Null => {
                self.clear();
                Ok(true)
            }
            _ => d.mismatch(node, &Self::go_type()),
        }
    }
}
