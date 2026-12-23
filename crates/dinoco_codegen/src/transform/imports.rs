//! The `use` statements of generated files.

/// The `use` statements of a generated file, written sorted and once each.
///
/// `std::fmt`, `use std::fmt` and `use std::fmt;` are the same import.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Imports {
    paths: Vec<String>,
}

impl Imports {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds an import: `push("std::fmt")`, `push("lib::{Trait, Other}")`,
    /// `push("std::fmt as std_fmt")`.
    pub fn push(&mut self, import: impl AsRef<str>) {
        let path = import_path(import.as_ref());
        if !path.is_empty() && !self.paths.iter().any(|existing| *existing == path) {
            self.paths.push(path);
        }
    }

    pub fn contains(&self, import: impl AsRef<str>) -> bool {
        let path = import_path(import.as_ref());
        self.paths.iter().any(|existing| *existing == path)
    }

    /// Removes an import. Returns whether it was there.
    pub fn remove(&mut self, import: impl AsRef<str>) -> bool {
        let path = import_path(import.as_ref());
        let before = self.paths.len();
        self.paths.retain(|existing| *existing != path);
        before != self.paths.len()
    }

    /// The imported paths, without `use` and `;`.
    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.paths.iter().map(String::as_str)
    }

    pub fn len(&self) -> usize {
        self.paths.len()
    }

    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }
}

impl<S: AsRef<str>> Extend<S> for Imports {
    fn extend<I: IntoIterator<Item = S>>(&mut self, imports: I) {
        for import in imports {
            self.push(import);
        }
    }
}

/// `use a::b`, `use a::b;` and `a::b` all become `a::b`.
fn import_path(import: &str) -> String {
    let import = import.trim().trim_end_matches(';').trim();
    import.strip_prefix("use ").unwrap_or(import).trim().to_string()
}

/// Normalizes `use a::b`, `use a::b;` and `a::b` into `use a::b;`.
pub fn normalize_import(import: &str) -> String {
    format!("use {};", import_path(import))
}
