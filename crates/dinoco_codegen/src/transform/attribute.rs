//! Attributes of generated items as a syntax tree: `#[path]`,
//! `#[path(meta, ...)]` and `#[path = value]`, with `derive` and doc
//! comments as attributes too.

use std::collections::HashMap;
use std::fmt::{self, Display};

use super::scan::{closing_bracket, escape_str, is_ident, is_ident_char, is_number, split_top_level, unquote_str};

/// A value in an attribute: the `"camelCase"` of `rename_all = "camelCase"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    /// A string literal, held unescaped. `Value::Str("a\"b")` renders `"a\"b"`.
    Str(String),
    Bool(bool),
    /// A number literal as written: `5`, `-1`, `2.5`, `10u8`.
    Number(String),
    /// Any other Rust expression, written verbatim: a path, a call, a block.
    Expr(String),
}

impl Value {
    pub fn str(value: impl Into<String>) -> Self {
        Self::Str(value.into())
    }

    /// An expression written as is. Takes anything `ToString`, including a
    /// `quote!` token stream.
    pub fn expr(source: impl ToString) -> Self {
        Self::Expr(source.to_string().trim().to_string())
    }

    /// Reads Rust source: a string, boolean or number literal becomes that
    /// variant, anything else an [`Value::Expr`].
    pub fn parse(source: impl AsRef<str>) -> Self {
        let source = source.as_ref().trim();
        if let Some(value) = unquote_str(source) {
            return Self::Str(value);
        }
        match source {
            "true" => Self::Bool(true),
            "false" => Self::Bool(false),
            _ if is_number(source) => Self::Number(source.to_string()),
            _ => Self::Expr(source.to_string()),
        }
    }

    /// The content of a string literal.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(value) => Some(value),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            _ => None,
        }
    }
}

impl Display for Value {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Str(value) => write!(formatter, "\"{}\"", escape_str(value)),
            Self::Bool(value) => write!(formatter, "{value}"),
            Self::Number(value) | Self::Expr(value) => formatter.write_str(value),
        }
    }
}

impl From<&str> for Value {
    fn from(value: &str) -> Self {
        Self::Str(value.to_string())
    }
}

impl From<String> for Value {
    fn from(value: String) -> Self {
        Self::Str(value)
    }
}

impl From<&String> for Value {
    fn from(value: &String) -> Self {
        Self::Str(value.clone())
    }
}

impl From<bool> for Value {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

macro_rules! number_values {
    ($($ty:ty),*) => {
        $(
            impl From<$ty> for Value {
                fn from(value: $ty) -> Self {
                    Self::Number(value.to_string())
                }
            }
        )*
    };
}

number_values!(i8, i16, i32, i64, i128, isize, u8, u16, u32, u64, u128, usize);

impl From<f64> for Value {
    fn from(value: f64) -> Self {
        // `{:?}` keeps the `.0` of whole numbers, so the literal stays a float.
        Self::Number(format!("{value:?}"))
    }
}

impl From<f32> for Value {
    fn from(value: f32) -> Self {
        Self::Number(format!("{value:?}"))
    }
}

/// One entry inside an attribute's parentheses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Meta {
    /// `skip`, `Debug`, `primary_key`.
    Path(String),
    /// `rename_all = "camelCase"`.
    NameValue(String, Value),
    /// `length(min = 1, max = 20)`.
    List(String, Vec<Meta>),
}

impl Meta {
    pub fn path(path: impl Into<String>) -> Self {
        Self::Path(path.into())
    }

    pub fn name_value(name: impl Into<String>, value: impl Into<Value>) -> Self {
        Self::NameValue(name.into(), value.into())
    }

    pub fn list(name: impl Into<String>, metas: impl IntoIterator<Item = Meta>) -> Self {
        Self::List(name.into(), metas.into_iter().collect())
    }

    /// The path that names the entry: `rename_all` in `rename_all = "..."`.
    pub fn name(&self) -> &str {
        match self {
            Self::Path(name) | Self::NameValue(name, _) | Self::List(name, _) => name,
        }
    }

    /// The value of a `name = value` entry.
    pub fn value(&self) -> Option<&Value> {
        match self {
            Self::NameValue(_, value) => Some(value),
            _ => None,
        }
    }

    /// The entries of a `name(...)` entry.
    pub fn metas(&self) -> &[Meta] {
        match self {
            Self::List(_, metas) => metas,
            _ => &[],
        }
    }

    fn parse(source: &str) -> Option<Self> {
        let source = source.trim();
        let (path, rest) = split_path(source)?;
        let rest = rest.trim_start();
        if rest.is_empty() {
            return Some(Self::Path(path));
        }
        if let Some(value) = rest.strip_prefix('=') {
            let value = value.trim();
            return (!value.is_empty()).then(|| Self::NameValue(path, Value::parse(value)));
        }
        if rest.starts_with('(') && closing_bracket(rest, 0) == Some(rest.len() - 1) {
            return Some(Self::List(path, parse_metas(&rest[1..rest.len() - 1])?));
        }
        None
    }
}

impl Display for Meta {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Path(name) => formatter.write_str(name),
            Self::NameValue(name, value) => write!(formatter, "{name} = {value}"),
            Self::List(name, metas) => {
                write!(formatter, "{name}(")?;
                write_metas(formatter, metas)?;
                formatter.write_str(")")
            }
        }
    }
}

/// What follows an attribute's path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttributeArgs {
    /// `#[path]`
    None,
    /// `#[path(meta, ...)]`
    List(Vec<Meta>),
    /// `#[path = value]`
    Value(Value),
    /// `#[path(...)]` whose content is not a list of entries, kept verbatim.
    Raw(String),
}

/// An attribute of a generated item, field or variant.
///
/// ```ignore
/// Attribute::derive("Hash");                               // #[derive(Hash)]
/// Attribute::new("serde").meta("rename_all", "camelCase"); // #[serde(rename_all = "camelCase")]
/// Attribute::new("serde").flag("skip");                    // #[serde(skip)]
/// Attribute::new("deprecated").value("use `name`");        // #[deprecated = "use `name`"]
/// Attribute::doc("The user's display name.");              // /// The user's display name.
/// Attribute::parse(r#"#[serde(default)]"#)?;
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attribute {
    path: String,
    args: AttributeArgs,
}

impl Attribute {
    /// `#[path]`, ready to take entries with [`meta`](Self::meta),
    /// [`flag`](Self::flag) and [`list`](Self::list).
    pub fn new(path: impl Into<String>) -> Self {
        Self { path: path.into().trim().to_string(), args: AttributeArgs::None }
    }

    /// `#[derive(path)]`.
    pub fn derive(path: impl Into<String>) -> Self {
        Self::new("derive").flag(path)
    }

    /// `#[derive(a, b, ...)]`.
    pub fn derives<I, S>(paths: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        paths.into_iter().fold(Self::new("derive"), |attribute, path| attribute.flag(path))
    }

    /// A doc comment, rendered as `/// text`, one line per line of `text`.
    pub fn doc(text: impl Into<String>) -> Self {
        Self::new("doc").value(Value::Str(text.into()))
    }

    /// Reads an attribute from Rust source, such as `#[serde(default)]`. Takes
    /// anything `ToString`, including a `quote!` token stream.
    pub fn parse(source: impl ToString) -> Result<Self, ParseError> {
        let source = source.to_string();
        let error = || ParseError { source: source.clone() };
        let inner = source.trim().strip_prefix('#').ok_or_else(error)?.trim_start();
        if !inner.starts_with('[') || closing_bracket(inner, 0) != Some(inner.len() - 1) {
            return Err(error());
        }
        let inner = inner[1..inner.len() - 1].trim();
        let (path, rest) = split_path(inner).ok_or_else(error)?;
        let rest = rest.trim();

        let args = if rest.is_empty() {
            AttributeArgs::None
        } else if let Some(value) = rest.strip_prefix('=') {
            AttributeArgs::Value(Value::parse(value))
        } else if rest.starts_with('(') && closing_bracket(rest, 0) == Some(rest.len() - 1) {
            let content = &rest[1..rest.len() - 1];
            match parse_metas(content) {
                Some(metas) => AttributeArgs::List(metas),
                None => AttributeArgs::Raw(content.trim().to_string()),
            }
        } else {
            return Err(error());
        };

        Ok(Self { path, args })
    }

    /// Adds `name = value` inside the parentheses.
    pub fn meta(mut self, name: impl Into<String>, value: impl Into<Value>) -> Self {
        self.push(Meta::NameValue(name.into(), value.into()));
        self
    }

    /// Adds a bare path inside the parentheses: `skip` in `#[serde(skip)]`.
    pub fn flag(mut self, name: impl Into<String>) -> Self {
        self.push(Meta::Path(name.into()));
        self
    }

    /// Adds `name(...)` inside the parentheses.
    pub fn list(mut self, name: impl Into<String>, metas: impl IntoIterator<Item = Meta>) -> Self {
        self.push(Meta::list(name, metas));
        self
    }

    /// Makes this attribute `#[path = value]`.
    pub fn value(mut self, value: impl Into<Value>) -> Self {
        self.args = AttributeArgs::Value(value.into());
        self
    }

    /// The path: `serde` in `#[serde(skip)]`, `rustfmt::skip` in `#[rustfmt::skip]`.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Whether the attribute's path is `path`.
    pub fn is(&self, path: &str) -> bool {
        self.path == path.trim()
    }

    pub fn args(&self) -> &AttributeArgs {
        &self.args
    }

    /// The entries inside the parentheses; empty for any other form.
    pub fn metas(&self) -> &[Meta] {
        match &self.args {
            AttributeArgs::List(metas) => metas,
            _ => &[],
        }
    }

    /// The first entry named `name`.
    pub fn get(&self, name: &str) -> Option<&Meta> {
        self.metas().iter().find(|meta| meta.name() == name)
    }

    /// Whether an entry is named `name`: `has("skip")` on `#[serde(skip)]`.
    pub fn has(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    /// The value of the `name = value` entry, or of `#[path = value]` itself
    /// when `name` is the attribute's path.
    pub fn get_value(&self, name: &str) -> Option<&Value> {
        match &self.args {
            AttributeArgs::Value(value) if name == self.path => Some(value),
            _ => self.get(name).and_then(Meta::value),
        }
    }

    /// Adds `meta` inside the parentheses, unless an equal entry is there.
    /// An attribute without parentheses gets them.
    pub fn push(&mut self, meta: Meta) {
        let metas = self.metas_mut();
        if !metas.contains(&meta) {
            metas.push(meta);
        }
    }

    /// Sets `name = value`, replacing the entries named `name`.
    pub fn set(&mut self, name: impl Into<String>, value: impl Into<Value>) {
        let name = name.into();
        let value = value.into();
        let metas = self.metas_mut();
        match metas.iter().position(|meta| meta.name() == name) {
            Some(index) => {
                metas[index] = Meta::NameValue(name.clone(), value);
                let mut seen = false;
                metas.retain(|meta| {
                    if meta.name() != name {
                        return true;
                    }
                    let keep = !seen;
                    seen = true;
                    keep
                });
            }
            None => metas.push(Meta::NameValue(name, value)),
        }
    }

    /// Removes the entries named `name`. Returns whether there was one.
    pub fn remove(&mut self, name: &str) -> bool {
        let AttributeArgs::List(metas) = &mut self.args else {
            return false;
        };
        let before = metas.len();
        metas.retain(|meta| meta.name() != name);
        before != metas.len()
    }

    /// Keeps only the entries `keep` returns `true` for.
    pub fn retain(&mut self, keep: impl FnMut(&Meta) -> bool) {
        if let AttributeArgs::List(metas) = &mut self.args {
            metas.retain(keep);
        }
    }

    pub fn is_derive(&self) -> bool {
        self.path == "derive"
    }

    pub fn is_doc(&self) -> bool {
        self.path == "doc" && matches!(self.args, AttributeArgs::Value(Value::Str(_)))
    }

    fn metas_mut(&mut self) -> &mut Vec<Meta> {
        if !matches!(self.args, AttributeArgs::List(_)) {
            self.args = AttributeArgs::List(Vec::new());
        }
        match &mut self.args {
            AttributeArgs::List(metas) => metas,
            _ => unreachable!("set to a list above"),
        }
    }

    /// Writes the attribute on its own lines, each prefixed with `indent`.
    pub(crate) fn render(&self, indent: &str, out: &mut String) {
        if let (true, AttributeArgs::Value(Value::Str(text))) = (self.path == "doc", &self.args) {
            for line in text.lines() {
                out.push_str(indent);
                out.push_str("///");
                if !line.is_empty() {
                    out.push(' ');
                    out.push_str(line);
                }
                out.push('\n');
            }
            if text.is_empty() {
                out.push_str(indent);
                out.push_str("///\n");
            }
            return;
        }
        out.push_str(indent);
        out.push_str(&self.to_string());
        out.push('\n');
    }
}

impl Display for Attribute {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "#[{}", self.path)?;
        match &self.args {
            AttributeArgs::None => {}
            AttributeArgs::List(metas) => {
                formatter.write_str("(")?;
                write_metas(formatter, metas)?;
                formatter.write_str(")")?;
            }
            AttributeArgs::Value(value) => write!(formatter, " = {value}")?,
            AttributeArgs::Raw(content) => write!(formatter, "({content})")?,
        }
        formatter.write_str("]")
    }
}

impl std::str::FromStr for Attribute {
    type Err = ParseError;

    fn from_str(source: &str) -> Result<Self, Self::Err> {
        Self::parse(source)
    }
}

/// The text given to [`Attribute::parse`] is not an attribute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    source: String,
}

impl Display for ParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "`{}` is not an attribute such as `#[serde(default)]`", self.source.trim())
    }
}

impl std::error::Error for ParseError {}

/// The attributes of an item, field or variant, in the order they are
/// written. Derives always merge into the first `#[derive(...)]`, written
/// before every other attribute, so a derive's helper attributes can follow it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Attributes {
    items: Vec<Attribute>,
}

impl Attributes {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds `attribute` at the end. An attribute already present is skipped,
    /// and so is a derive of a trait already derived (compared by the last
    /// path segment, so `serde::Serialize` matches `::dinoco::serde::Serialize`).
    pub fn push(&mut self, attribute: Attribute) {
        if attribute.is_derive() {
            for meta in attribute.metas() {
                self.add_derive(meta.name());
            }
            return;
        }
        if !self.items.contains(&attribute) {
            self.items.push(attribute);
        }
    }

    /// Adds `attribute` at `index` (clamped to the end), with the same rules
    /// as [`push`](Self::push). Derives always go to the first `#[derive]`.
    pub fn insert(&mut self, index: usize, attribute: Attribute) {
        if attribute.is_derive() || self.items.contains(&attribute) {
            return self.push(attribute);
        }
        let index = index.min(self.items.len());
        self.items.insert(index, attribute);
    }

    /// Whether an attribute's path is `path`: `contains("serde")`.
    pub fn contains(&self, path: &str) -> bool {
        self.get(path).is_some()
    }

    /// The first attribute whose path is `path`.
    pub fn get(&self, path: &str) -> Option<&Attribute> {
        self.items.iter().find(|attribute| attribute.is(path))
    }

    pub fn get_mut(&mut self, path: &str) -> Option<&mut Attribute> {
        self.items.iter_mut().find(|attribute| attribute.is(path))
    }

    /// The first attribute whose path is `path`, added empty when missing.
    pub fn get_or_insert(&mut self, path: &str) -> &mut Attribute {
        let index = match self.items.iter().position(|attribute| attribute.is(path)) {
            Some(index) => index,
            None => {
                self.items.push(Attribute::new(path));
                self.items.len() - 1
            }
        };
        &mut self.items[index]
    }

    /// Every attribute whose path is `path`.
    pub fn all<'a>(&'a self, path: &'a str) -> impl Iterator<Item = &'a Attribute> + 'a {
        self.items.iter().filter(move |attribute| attribute.is(path))
    }

    /// Removes every attribute whose path is `path`. Returns whether there was one.
    pub fn remove(&mut self, path: &str) -> bool {
        let before = self.items.len();
        self.items.retain(|attribute| !attribute.is(path));
        before != self.items.len()
    }

    pub fn retain(&mut self, keep: impl FnMut(&Attribute) -> bool) {
        self.items.retain(keep);
    }

    pub fn iter(&self) -> std::slice::Iter<'_, Attribute> {
        self.items.iter()
    }

    pub fn iter_mut(&mut self) -> std::slice::IterMut<'_, Attribute> {
        self.items.iter_mut()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }

    /// The derived traits, as written: `Debug`, `::dinoco::serde::Serialize`.
    pub fn derives(&self) -> impl Iterator<Item = &str> {
        self.items
            .iter()
            .filter(|attribute| attribute.is_derive())
            .flat_map(|attribute| attribute.metas())
            .map(Meta::name)
    }

    /// Whether a trait is derived, compared by the last path segment.
    pub fn has_derive(&self, path: &str) -> bool {
        self.derives().any(|derive| last_segment(derive) == last_segment(path))
    }

    /// Stops deriving a trait, compared by the last path segment. Returns
    /// whether it was derived.
    pub fn remove_derive(&mut self, path: &str) -> bool {
        let mut removed = false;
        for attribute in self.items.iter_mut().filter(|attribute| attribute.is_derive()) {
            attribute.retain(|meta| {
                let keep = last_segment(meta.name()) != last_segment(path);
                removed |= !keep;
                keep
            });
        }
        self.items.retain(|attribute| !attribute.is_derive() || !attribute.metas().is_empty());
        removed
    }

    fn add_derive(&mut self, path: &str) {
        if self.has_derive(path) {
            return;
        }
        let path = path.trim().to_string();
        match self.items.iter_mut().find(|attribute| attribute.is_derive()) {
            Some(derive) => derive.push(Meta::Path(path)),
            None => self.items.insert(0, Attribute::new("derive").flag(path)),
        }
    }

    /// Writes the attributes, the derive first, each line prefixed with `indent`.
    pub(crate) fn render(&self, indent: &str, out: &mut String) {
        let (derives, others): (Vec<_>, Vec<_>) = self.items.iter().partition(|attribute| attribute.is_derive());
        // Doc comments go first, as `///` lines do above any attribute.
        let (docs, others): (Vec<_>, Vec<_>) = others.into_iter().partition(|attribute| attribute.is_doc());
        for attribute in docs.into_iter().chain(derives).chain(others) {
            attribute.render(indent, out);
        }
    }
}

impl<'a> IntoIterator for &'a Attributes {
    type Item = &'a Attribute;
    type IntoIter = std::slice::Iter<'a, Attribute>;

    fn into_iter(self) -> Self::IntoIter {
        self.items.iter()
    }
}

impl Extend<Attribute> for Attributes {
    fn extend<I: IntoIterator<Item = Attribute>>(&mut self, attributes: I) {
        for attribute in attributes {
            self.push(attribute);
        }
    }
}

impl FromIterator<Attribute> for Attributes {
    fn from_iter<I: IntoIterator<Item = Attribute>>(attributes: I) -> Self {
        let mut collected = Self::new();
        collected.extend(attributes);
        collected
    }
}

pub(crate) fn last_segment(path: &str) -> &str {
    path.trim().rsplit("::").next().unwrap_or(path).trim()
}

/// Splits a leading path (`a`, `a::b`, `::a::b`, with spaces around `::`
/// as `quote!` writes them) from what follows it.
fn split_path(source: &str) -> Option<(String, &str)> {
    let mut path = String::new();
    let mut rest = source.trim_start();
    if let Some(after) = rest.strip_prefix("::") {
        path.push_str("::");
        rest = after.trim_start();
    }
    loop {
        let raw = if rest.starts_with("r#") { 2 } else { 0 };
        let end = rest[raw..].find(|ch: char| !is_ident_char(ch)).map_or(rest.len(), |index| raw + index);
        let segment = &rest[..end];
        if !is_ident(segment) {
            return None;
        }
        path.push_str(segment);
        rest = &rest[end..];
        match rest.trim_start().strip_prefix("::") {
            Some(after) => {
                path.push_str("::");
                rest = after.trim_start();
            }
            None => return Some((path, rest)),
        }
    }
}

fn parse_metas(source: &str) -> Option<Vec<Meta>> {
    if source.trim().is_empty() {
        return Some(Vec::new());
    }
    // A `,` the list does not split on (inside `<...>`, say) leaves a part
    // that is no entry, and the caller keeps the content verbatim.
    split_top_level(source, ',').into_iter().map(Meta::parse).collect()
}

fn write_metas(formatter: &mut fmt::Formatter<'_>, metas: &[Meta]) -> fmt::Result {
    for (index, meta) in metas.iter().enumerate() {
        if index > 0 {
            formatter.write_str(", ")?;
        }
        write!(formatter, "{meta}")?;
    }
    Ok(())
}

impl Attributes {
    /// Renames the paths `renames` names in the attributes' expressions: the
    /// enum of a `default = Status::Active`.
    pub(crate) fn rename_paths(&mut self, renames: &HashMap<String, String>) {
        for attribute in &mut self.items {
            match &mut attribute.args {
                AttributeArgs::List(metas) => metas.iter_mut().for_each(|meta| meta.rename_paths(renames)),
                AttributeArgs::Value(value) => value.rename_paths(renames),
                AttributeArgs::None | AttributeArgs::Raw(_) => {}
            }
        }
    }
}

impl Meta {
    fn rename_paths(&mut self, renames: &HashMap<String, String>) {
        match self {
            Meta::NameValue(_, value) => value.rename_paths(renames),
            Meta::List(_, metas) => metas.iter_mut().for_each(|meta| meta.rename_paths(renames)),
            Meta::Path(_) => {}
        }
    }
}

impl Value {
    fn rename_paths(&mut self, renames: &HashMap<String, String>) {
        if let Value::Expr(expr) = self {
            *expr = rename_expr_paths(expr, renames);
        }
    }
}

/// `expr` with every path that starts with a name in `renames` (`Status::`)
/// starting with its new name instead. Names inside a longer path
/// (`a::Status::`) and string literals are left alone.
pub(crate) fn rename_expr_paths(expr: &str, renames: &HashMap<String, String>) -> String {
    let bytes = expr.as_bytes();
    let mut out = String::with_capacity(expr.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'"' {
            let end = string_literal_end(bytes, index);
            out.push_str(&expr[index..end]);
            index = end;
            continue;
        }
        let starts_ident = (byte.is_ascii_alphabetic() || byte == b'_')
            && (index == 0 || !is_ident_char(bytes[index - 1] as char))
            && !expr[..index].ends_with("::");
        if !starts_ident {
            let ch = expr[index..].chars().next().expect("a character at a char boundary");
            out.push(ch);
            index += ch.len_utf8();
            continue;
        }
        let end = index + expr[index..].find(|c: char| !is_ident_char(c)).unwrap_or(expr.len() - index);
        let ident = &expr[index..end];
        match renames.get(ident) {
            Some(name) if expr[end..].starts_with("::") => out.push_str(name),
            _ => out.push_str(ident),
        }
        index = end;
    }
    out
}

/// The index just past the string literal that starts at `start`.
fn string_literal_end(bytes: &[u8], start: usize) -> usize {
    let mut index = start + 1;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'"' => return index + 1,
            _ => index += 1,
        }
    }
    bytes.len()
}
