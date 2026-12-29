//! "Did you mean ...?": similar names, and how they are listed.

use std::sync::Arc;

use crate::schema::{Schema, fields_of};
use crate::types::TypeDef;

/// How many cells of edit distance tables one validation may compute, so
/// that a document full of misspelled names stays cheap to reject even
/// against a huge schema. Later errors just come without suggestions.
const BUDGET: usize = 50_000_000;

/// Finds similar names, within a [`BUDGET`].
pub(super) struct Suggester {
    left: usize,
    rows: [Vec<u32>; 2],
}

impl Default for Suggester {
    fn default() -> Self {
        Self { left: BUDGET, rows: Default::default() }
    }
}

impl Suggester {
    /// Suggests nothing: a schema that is not introspectable must not show
    /// its names in errors either.
    pub fn off() -> Self {
        Self { left: 0, ..Default::default() }
    }

    /// The options similar to `input`, the closest first; equally close ones
    /// in alphabetical order (graphql-go: in random order).
    pub fn similar<'a>(&mut self, input: &str, options: impl IntoIterator<Item = &'a Arc<str>>) -> Vec<&'a str> {
        if self.left == 0 {
            return Vec::new();
        }
        let mut found: Vec<(u32, &str)> = Vec::new();
        for option in options {
            // No alternative is further away than half of the longer name.
            let threshold = (input.len() / 2).max(option.len() / 2).max(1);
            if input.len().abs_diff(option.len()) > threshold {
                continue;
            }
            let Some(left) = self.left.checked_sub(input.len().saturating_mul(option.len())) else {
                return Vec::new();
            };
            self.left = left;
            let distance = self.distance(input, option);
            if distance as usize <= threshold {
                found.push((distance, option));
            }
        }
        found.sort_unstable();
        found.into_iter().map(|(_, option)| option).collect()
    }

    /// The number of byte insertions, deletions and substitutions that turn
    /// `a` into `b`.
    fn distance(&mut self, a: &str, b: &str) -> u32 {
        let [prev, row] = &mut self.rows;
        prev.clear();
        prev.extend(0..=b.len() as u32);
        for (i, x) in a.bytes().enumerate() {
            row.clear();
            let mut last = i as u32 + 1;
            row.push(last);
            for (y, above) in b.bytes().zip(prev.windows(2)) {
                last = (above[1] + 1).min(last + 1).min(above[0] + u32::from(x != y));
                row.push(last);
            }
            std::mem::swap(prev, row);
        }
        prev.last().copied().unwrap_or(0)
    }

    /// The types a field missing on the abstract type `ty` could be selected
    /// on: the interfaces of its possible types, the most common first, then
    /// the possible types themselves.
    pub fn types_with_field<'a>(&mut self, schema: &'a Schema, ty: &TypeDef, field: &str) -> Vec<&'a str> {
        if self.left == 0 {
            return Vec::new();
        }
        let mut interfaces: Vec<(usize, &str)> = Vec::new();
        let mut objects: Vec<&str> = Vec::new();
        let possible = schema.possible_types(ty.name());
        let Some(left) = self.left.checked_sub(possible.len().saturating_mul(16)) else {
            return Vec::new();
        };
        self.left = left;
        for name in possible {
            let Some(TypeDef::Object(object)) = schema.get_type(name) else { continue };
            if !object.fields.contains_key(field) {
                continue;
            }
            objects.push(&object.name);
            for i in &object.interfaces {
                if !schema.get_type(i).and_then(fields_of).is_some_and(|f| f.contains_key(field)) {
                    continue;
                }
                match interfaces.iter_mut().find(|(_, n)| *n == &**i) {
                    Some((count, _)) => *count += 1,
                    None => interfaces.push((1, i)),
                }
            }
        }
        interfaces.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
        objects.sort_unstable();
        interfaces.into_iter().map(|(_, n)| n).chain(objects).collect()
    }
}

/// `"A", "B", or "C"`: at most five of the names.
pub(super) fn quoted_or_list(names: &[&str]) -> String {
    let quoted: Vec<String> = names.iter().take(5).map(|n| format!("\"{n}\"")).collect();
    match quoted.as_slice() {
        [] => String::new(),
        [one] => one.clone(),
        [a, b] => format!("{a} or {b}"),
        [init @ .., last] => format!("{}, or {last}", init.join(", ")),
    }
}

/// Appends ` Did you mean ...?` if there is anything to suggest.
pub(super) fn did_you_mean(mut message: String, names: &[&str]) -> String {
    if !names.is_empty() {
        message.push_str(" Did you mean ");
        message.push_str(&quoted_or_list(names));
        message.push('?');
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    fn similar(input: &str, options: &[&str]) -> Vec<String> {
        let options: Vec<Arc<str>> = options.iter().map(|o| Arc::from(*o)).collect();
        Suggester::default().similar(input, &options).into_iter().map(str::to_owned).collect()
    }

    #[test]
    fn suggestion_list() {
        assert_eq!(similar("", &["a"]), ["a"]);
        assert!(similar("input", &[]).is_empty());
        assert_eq!(similar("abc", &["a", "ab", "abc"]), ["abc", "ab"]);
        // Ties are alphabetical, whatever the order of the options.
        assert_eq!(similar("abc", &["abz", "aby", "xyz"]), ["aby", "abz"]);
    }

    #[test]
    fn or_list() {
        assert_eq!(quoted_or_list(&[]), "");
        assert_eq!(quoted_or_list(&["A"]), r#""A""#);
        assert_eq!(quoted_or_list(&["A", "B"]), r#""A" or "B""#);
        assert_eq!(quoted_or_list(&["A", "B", "C", "D", "E", "F"]), r#""A", "B", "C", "D", or "E""#);
    }

    #[test]
    fn budget_ends_suggestions() {
        let mut s = Suggester { left: 10, ..Default::default() };
        let options: [Arc<str>; 1] = ["abd".into()];
        assert_eq!(s.similar("abc", &options), ["abd"]);
        assert!(s.similar("abc", &options).is_empty());
    }
}
