//! Rust types as a syntax tree: paths with generic arguments, references,
//! tuples, arrays and slices. Anything else (`dyn Trait`, `fn(..)`, qualified
//! paths) is kept verbatim as [`Type::Raw`].

use std::collections::HashMap;
use std::convert::Infallible;
use std::fmt::{self, Display};
use std::str::FromStr;

use super::scan::{closing_bracket, is_ident, is_ident_char, literal_end};

/// The wrappers [`Type::inner_type`] looks through.
const WRAPPERS: [&str; 11] =
    ["Option", "Vec", "Box", "Rc", "Arc", "Cell", "RefCell", "VecDeque", "HashSet", "BTreeSet", "BinaryHeap"];

const PRIMITIVES: [&str; 17] = [
    "bool", "char", "str", "i8", "i16", "i32", "i64", "i128", "isize", "u8", "u16", "u32", "u64", "u128", "usize",
    "f32", "f64",
];

/// A Rust type of generated code: `String`, `Option<Box<Account>>`,
/// `::dinoco::chrono::DateTime<::dinoco::chrono::Utc>`.
///
/// ```ignore
/// let ty = Type::parse("Option<Vec<String>>");
/// assert!(ty.is_option());
/// assert!(ty.inner_type().is_some_and(Type::is_vec));
/// assert_eq!(Type::vec("u8").wrapped("Option").to_string(), "Option<Vec<u8>>");
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Type {
    /// `String`, `crate::Amount`, `Vec<T>`, `::std::collections::HashMap<K, V>`.
    Path(TypePath),
    /// `&T`, `&'static str`, `&mut T`.
    Reference { lifetime: Option<String>, mutable: bool, elem: Box<Type> },
    /// `()`, `(A, B)`.
    Tuple(Vec<Type>),
    /// `[T; N]`, the length kept as written.
    Array { elem: Box<Type>, len: String },
    /// `[T]`.
    Slice(Box<Type>),
    /// Any other type, written verbatim.
    Raw(String),
}

/// A path type: `::a::b<C>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypePath {
    /// The path starts with `::`.
    pub leading_colon: bool,
    pub segments: Vec<PathSegment>,
}

/// One segment of a path: `HashMap<K, V>` in `std::collections::HashMap<K, V>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathSegment {
    pub ident: String,
    pub args: Vec<GenericArg>,
}

/// A generic argument: a type, a lifetime (`'a`), or a constant (`32`, `{ N }`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GenericArg {
    Type(Type),
    Lifetime(String),
    Const(String),
}

impl Type {
    /// Reads a type from Rust source. Never fails: text that is no path,
    /// reference, tuple, array or slice becomes a [`Type::Raw`].
    pub fn parse(source: impl AsRef<str>) -> Self {
        let source = source.as_ref().trim();
        let mut parser = Parser { source, position: 0 };
        match parser.ty() {
            Some(ty) if parser.at_end() => ty,
            _ => Self::Raw(source.to_string()),
        }
    }

    /// A path type such as `crate::Amount`, with generic arguments when the
    /// text has them.
    pub fn path(path: impl AsRef<str>) -> Self {
        Self::parse(path)
    }

    /// `path<args...>`: `Type::generic("HashMap", ["String", "i64"])`.
    pub fn generic<I, T>(path: impl AsRef<str>, args: I) -> Self
    where
        I: IntoIterator<Item = T>,
        T: Into<Type>,
    {
        let mut ty = Self::parse(path);
        let args = args.into_iter().map(|arg| GenericArg::Type(arg.into()));
        match &mut ty {
            Self::Path(path) if !path.segments.is_empty() => {
                path.segments.last_mut().expect("a segment").args.extend(args);
                ty
            }
            _ => {
                let args = args.map(|arg| arg.to_string()).collect::<Vec<_>>().join(", ");
                Self::Raw(format!("{ty}<{args}>"))
            }
        }
    }

    /// `Option<inner>`.
    pub fn option(inner: impl Into<Type>) -> Self {
        Self::generic("Option", [inner.into()])
    }

    /// `Vec<inner>`.
    pub fn vec(inner: impl Into<Type>) -> Self {
        Self::generic("Vec", [inner.into()])
    }

    /// `Box<inner>`.
    pub fn boxed(inner: impl Into<Type>) -> Self {
        Self::generic("Box", [inner.into()])
    }

    /// `&inner`.
    pub fn reference(inner: impl Into<Type>) -> Self {
        Self::Reference { lifetime: None, mutable: false, elem: Box::new(inner.into()) }
    }

    /// This type inside `wrapper`: `String` wrapped in `"Vec"` is `Vec<String>`.
    pub fn wrapped(self, wrapper: impl AsRef<str>) -> Self {
        Self::generic(wrapper, [self])
    }

    /// Wraps this type in `wrapper` in place.
    pub fn wrap(&mut self, wrapper: impl AsRef<str>) {
        let inner = std::mem::replace(self, Self::Tuple(Vec::new()));
        *self = inner.wrapped(wrapper);
    }

    /// Replaces a wrapper ([`inner_type`](Self::inner_type)) with the type
    /// inside it. Returns whether this type was a wrapper.
    pub fn unwrap_inner(&mut self) -> bool {
        match self.inner_type().cloned() {
            Some(inner) => {
                *self = inner;
                true
            }
            None => false,
        }
    }

    /// The last path segment's name: `HashMap` for `std::collections::HashMap<K, V>`.
    pub fn name(&self) -> Option<&str> {
        self.last_segment().map(|segment| segment.ident.as_str())
    }

    /// Whether this is the path type `path`, compared by the last segment
    /// (`is("Utc")`), or by the whole path when `path` has several
    /// (`is("chrono::Utc")`; a leading `::` is ignored on both sides).
    pub fn is(&self, path: &str) -> bool {
        let Self::Path(own) = self else {
            return false;
        };
        let path = path.trim().trim_start_matches("::");
        if !path.contains("::") {
            return own.segments.last().is_some_and(|segment| segment.ident == path);
        }
        let own = own.segments.iter().map(|segment| segment.ident.as_str()).collect::<Vec<_>>().join("::");
        own == path || own.ends_with(&format!("::{path}"))
    }

    pub fn as_path(&self) -> Option<&TypePath> {
        match self {
            Self::Path(path) => Some(path),
            _ => None,
        }
    }

    pub fn as_path_mut(&mut self) -> Option<&mut TypePath> {
        match self {
            Self::Path(path) => Some(path),
            _ => None,
        }
    }

    /// The generic arguments of the last path segment.
    pub fn generic_args(&self) -> &[GenericArg] {
        self.last_segment().map_or(&[], |segment| &segment.args)
    }

    /// The type arguments of the last path segment: `K` and `V` of `HashMap<K, V>`.
    pub fn type_args(&self) -> impl Iterator<Item = &Type> {
        self.generic_args().iter().filter_map(|arg| match arg {
            GenericArg::Type(ty) => Some(ty),
            _ => None,
        })
    }

    pub fn is_option(&self) -> bool {
        self.is_wrapper("Option")
    }

    pub fn is_vec(&self) -> bool {
        self.is_wrapper("Vec")
    }

    pub fn is_box(&self) -> bool {
        self.is_wrapper("Box")
    }

    /// Whether this is one of Rust's primitive types: `bool`, `char`, `str`,
    /// the integers and the floats. `String` is not.
    pub fn is_primitive(&self) -> bool {
        self.last_segment()
            .is_some_and(|segment| segment.args.is_empty() && PRIMITIVES.contains(&segment.ident.as_str()))
    }

    pub fn is_reference(&self) -> bool {
        matches!(self, Self::Reference { .. })
    }

    /// `()`.
    pub fn is_unit(&self) -> bool {
        matches!(self, Self::Tuple(elems) if elems.is_empty())
    }

    /// The type inside a wrapper: `T` of `Option<T>`, `Vec<T>`, `Box<T>`,
    /// `Rc<T>`, `Arc<T>`, `Cell<T>`, `RefCell<T>` and the single-type
    /// collections. `None` for any other type.
    pub fn inner_type(&self) -> Option<&Type> {
        let segment = self.last_segment()?;
        if !WRAPPERS.contains(&segment.ident.as_str()) || segment.args.len() != 1 {
            return None;
        }
        match &segment.args[0] {
            GenericArg::Type(inner) => Some(inner),
            _ => None,
        }
    }

    pub fn inner_type_mut(&mut self) -> Option<&mut Type> {
        let Self::Path(path) = self else {
            return None;
        };
        let segment = path.segments.last_mut()?;
        if !WRAPPERS.contains(&segment.ident.as_str()) || segment.args.len() != 1 {
            return None;
        }
        match &mut segment.args[0] {
            GenericArg::Type(inner) => Some(inner),
            _ => None,
        }
    }

    /// The type inside every wrapper: `Account` of `Option<Box<Account>>`.
    pub fn innermost_type(&self) -> &Type {
        let mut ty = self;
        while let Some(inner) = ty.inner_type() {
            ty = inner;
        }
        ty
    }

    fn is_wrapper(&self, name: &str) -> bool {
        self.last_segment().is_some_and(|segment| segment.ident == name && segment.args.len() == 1)
    }

    fn last_segment(&self) -> Option<&PathSegment> {
        match self {
            Self::Path(path) => path.segments.last(),
            _ => None,
        }
    }
}

impl Display for Type {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Path(path) => write!(formatter, "{path}"),
            Self::Reference { lifetime, mutable, elem } => {
                formatter.write_str("&")?;
                if let Some(lifetime) = lifetime {
                    write!(formatter, "{lifetime} ")?;
                }
                if *mutable {
                    formatter.write_str("mut ")?;
                }
                write!(formatter, "{elem}")
            }
            Self::Tuple(elems) => {
                formatter.write_str("(")?;
                for (index, elem) in elems.iter().enumerate() {
                    if index > 0 {
                        formatter.write_str(", ")?;
                    }
                    write!(formatter, "{elem}")?;
                }
                if elems.len() == 1 {
                    formatter.write_str(",")?;
                }
                formatter.write_str(")")
            }
            Self::Array { elem, len } => write!(formatter, "[{elem}; {len}]"),
            Self::Slice(elem) => write!(formatter, "[{elem}]"),
            Self::Raw(source) => formatter.write_str(source),
        }
    }
}

impl Display for TypePath {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.leading_colon {
            formatter.write_str("::")?;
        }
        for (index, segment) in self.segments.iter().enumerate() {
            if index > 0 {
                formatter.write_str("::")?;
            }
            formatter.write_str(&segment.ident)?;
            if !segment.args.is_empty() {
                formatter.write_str("<")?;
                for (index, arg) in segment.args.iter().enumerate() {
                    if index > 0 {
                        formatter.write_str(", ")?;
                    }
                    write!(formatter, "{arg}")?;
                }
                formatter.write_str(">")?;
            }
        }
        Ok(())
    }
}

impl Display for GenericArg {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Type(ty) => write!(formatter, "{ty}"),
            Self::Lifetime(lifetime) | Self::Const(lifetime) => formatter.write_str(lifetime),
        }
    }
}

impl From<&str> for Type {
    fn from(source: &str) -> Self {
        Self::parse(source)
    }
}

impl From<String> for Type {
    fn from(source: String) -> Self {
        Self::parse(source)
    }
}

impl From<&String> for Type {
    fn from(source: &String) -> Self {
        Self::parse(source)
    }
}

impl From<&Type> for Type {
    fn from(ty: &Type) -> Self {
        ty.clone()
    }
}

impl FromStr for Type {
    type Err = Infallible;

    fn from_str(source: &str) -> Result<Self, Self::Err> {
        Ok(Self::parse(source))
    }
}

/// A recursive-descent parser over the type's source text.
struct Parser<'a> {
    source: &'a str,
    position: usize,
}

impl<'a> Parser<'a> {
    fn rest(&self) -> &'a str {
        &self.source[self.position..]
    }

    fn skip_whitespace(&mut self) {
        let rest = self.rest();
        self.position += rest.len() - rest.trim_start().len();
    }

    fn at_end(&mut self) -> bool {
        self.skip_whitespace();
        self.position == self.source.len()
    }

    fn eat(&mut self, token: &str) -> bool {
        self.skip_whitespace();
        if self.rest().starts_with(token) {
            self.position += token.len();
            true
        } else {
            false
        }
    }

    /// `token` as a whole word, not the start of a longer identifier.
    fn eat_keyword(&mut self, keyword: &str) -> bool {
        self.skip_whitespace();
        let rest = self.rest();
        if rest.starts_with(keyword) && !rest[keyword.len()..].starts_with(is_ident_char) {
            self.position += keyword.len();
            true
        } else {
            false
        }
    }

    fn ident(&mut self) -> Option<String> {
        self.skip_whitespace();
        let rest = self.rest();
        let raw = if rest.starts_with("r#") { 2 } else { 0 };
        let end = rest[raw..].find(|ch: char| !is_ident_char(ch)).map_or(rest.len(), |index| raw + index);
        let ident = &rest[..end];
        if !is_ident(ident) || matches!(ident, "dyn" | "impl" | "fn" | "unsafe" | "extern" | "for") {
            return None;
        }
        self.position += end;
        Some(ident.to_string())
    }

    fn lifetime(&mut self) -> Option<String> {
        self.skip_whitespace();
        let rest = self.rest();
        if !rest.starts_with('\'') || literal_end(rest, 0).is_some() {
            return None;
        }
        let end = rest[1..].find(|ch: char| !is_ident_char(ch)).map_or(rest.len(), |index| index + 1);
        if end == 1 {
            return None;
        }
        self.position += end;
        Some(rest[..end].to_string())
    }

    fn ty(&mut self) -> Option<Type> {
        if self.eat("&") {
            let lifetime = self.lifetime();
            let mutable = self.eat_keyword("mut");
            let elem = Box::new(self.ty()?);
            return Some(Type::Reference { lifetime, mutable, elem });
        }

        if self.eat("(") {
            let mut elems = Vec::new();
            let mut comma = false;
            while !self.eat(")") {
                elems.push(self.ty()?);
                if self.eat(",") {
                    comma = true;
                } else if self.eat(")") {
                    break;
                } else {
                    return None;
                }
            }
            // `(T)` is `T` in parentheses, not a tuple.
            return if elems.len() == 1 && !comma { elems.pop() } else { Some(Type::Tuple(elems)) };
        }

        self.skip_whitespace();
        if self.rest().starts_with('[') {
            let open = self.position;
            self.position += 1;
            let elem = Box::new(self.ty()?);
            if self.eat(";") {
                let close = closing_bracket(self.source, open)?;
                let len = self.source[self.position..close].trim().to_string();
                self.position = close + 1;
                return (!len.is_empty()).then_some(Type::Array { elem, len });
            }
            return self.eat("]").then_some(Type::Slice(elem));
        }

        self.path().map(Type::Path)
    }

    fn path(&mut self) -> Option<TypePath> {
        let leading_colon = self.eat("::");
        let mut segments = Vec::new();
        loop {
            let ident = self.ident()?;
            self.skip_whitespace();
            let checkpoint = self.position;
            // `<...>`, or the turbofish `::<...>`.
            let generic = if self.eat("::") {
                self.eat("<") || {
                    self.position = checkpoint;
                    false
                }
            } else {
                self.eat("<")
            };
            let args = if generic { self.generic_args()? } else { Vec::new() };
            segments.push(PathSegment { ident, args });

            self.skip_whitespace();
            let checkpoint = self.position;
            if !self.eat("::") {
                break;
            }
            self.skip_whitespace();
            if !self.rest().starts_with(|ch: char| ch == '_' || ch.is_alphabetic()) {
                self.position = checkpoint;
                break;
            }
        }
        Some(TypePath { leading_colon, segments })
    }

    /// The arguments after a `<` already read, through the closing `>`.
    fn generic_args(&mut self) -> Option<Vec<GenericArg>> {
        let mut args = Vec::new();
        while !self.eat(">") {
            args.push(self.generic_arg()?);
            if !self.eat(",") {
                return self.eat(">").then_some(args);
            }
        }
        Some(args)
    }

    fn generic_arg(&mut self) -> Option<GenericArg> {
        if let Some(lifetime) = self.lifetime() {
            return Some(GenericArg::Lifetime(lifetime));
        }
        self.skip_whitespace();
        let rest = self.rest();
        if rest.starts_with('{') {
            let close = closing_bracket(rest, 0)?;
            self.position += close + 1;
            return Some(GenericArg::Const(rest[..=close].to_string()));
        }
        if rest.starts_with(|ch: char| ch.is_ascii_digit() || ch == '-') {
            let end = rest.find(|ch: char| matches!(ch, ',' | '>') || ch.is_whitespace()).unwrap_or(rest.len());
            self.position += end;
            return Some(GenericArg::Const(rest[..end].to_string()));
        }
        self.ty().map(GenericArg::Type)
    }
}

impl Type {
    /// Renames the one-segment paths `renames` names, wherever they appear:
    /// `User` in `Option<Box<User>>` becomes the name a multi-database
    /// workspace generates for it.
    pub(crate) fn rename_paths(&mut self, renames: &HashMap<String, String>) {
        match self {
            Type::Path(path) => {
                if !path.leading_colon
                    && let [segment] = path.segments.as_mut_slice()
                    && let Some(name) = renames.get(&segment.ident)
                {
                    segment.ident.clone_from(name);
                }
                for segment in &mut path.segments {
                    for arg in &mut segment.args {
                        if let GenericArg::Type(ty) = arg {
                            ty.rename_paths(renames);
                        }
                    }
                }
            }
            Type::Reference { elem, .. } | Type::Array { elem, .. } | Type::Slice(elem) => elem.rename_paths(renames),
            Type::Tuple(items) => items.iter_mut().for_each(|item| item.rename_paths(renames)),
            Type::Raw(_) => {}
        }
    }
}
