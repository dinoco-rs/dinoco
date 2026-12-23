//! `impl` blocks written after a generated type, and their methods.

use super::attribute::{Attribute, Attributes};
use super::ty::Type;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Visibility {
    #[default]
    Public,
    Crate,
    Private,
}

impl Visibility {
    fn prefix(self) -> &'static str {
        match self {
            Self::Public => "pub ",
            Self::Crate => "pub(crate) ",
            Self::Private => "",
        }
    }
}

/// How a method takes `self`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Receiver {
    /// `&self`
    #[default]
    Ref,
    /// `&mut self`
    RefMut,
    /// `self`
    Owned,
    /// No `self`: an associated function.
    None,
}

/// A method parameter: `name: ty`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Param {
    pub name: String,
    pub ty: Type,
}

/// A method or associated function.
///
/// ```ignore
/// Method::new("is_active").returns("bool").body("self.deleted_at.is_none()");
///
/// Method::new("with_name")
///     .receiver(Receiver::Owned)
///     .param("name", "String")
///     .returns("Self")
///     .body("Self { name, ..self }")
///     .attr(Attribute::new("must_use"))
///     .doc("Returns a copy with a new name.");
///
/// Method::function("table").returns("&'static str").body("\"user\"");
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Method {
    pub name: String,
    pub visibility: Visibility,
    pub is_async: bool,
    pub receiver: Receiver,
    pub params: Vec<Param>,
    /// `None` returns `()`.
    pub returns: Option<Type>,
    /// The text between the braces.
    pub body: String,
    pub attrs: Attributes,
}

impl Method {
    /// A public method taking `&self`, returning `()`, with an empty body.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            visibility: Visibility::Public,
            is_async: false,
            receiver: Receiver::Ref,
            params: Vec::new(),
            returns: None,
            body: String::new(),
            attrs: Attributes::new(),
        }
    }

    /// A public associated function: no `self`.
    pub fn function(name: impl Into<String>) -> Self {
        Self::new(name).receiver(Receiver::None)
    }

    pub fn receiver(mut self, receiver: Receiver) -> Self {
        self.receiver = receiver;
        self
    }

    /// Adds a parameter after the ones before it.
    pub fn param(mut self, name: impl Into<String>, ty: impl Into<Type>) -> Self {
        self.params.push(Param { name: name.into(), ty: ty.into() });
        self
    }

    pub fn returns(mut self, ty: impl Into<Type>) -> Self {
        self.returns = Some(ty.into());
        self
    }

    /// The text between the braces. Takes anything `ToString`, including a
    /// `quote!` token stream, which is written on one token-spaced line.
    pub fn body(mut self, body: impl ToString) -> Self {
        self.body = body.to_string();
        self
    }

    /// The method's visibility in an inherent `impl`. Methods of a trait
    /// `impl` are written without one, as Rust requires.
    pub fn visibility(mut self, visibility: Visibility) -> Self {
        self.visibility = visibility;
        self
    }

    /// Makes it an `async fn`.
    pub fn asynchronous(mut self) -> Self {
        self.is_async = true;
        self
    }

    pub fn attr(mut self, attribute: Attribute) -> Self {
        self.attrs.push(attribute);
        self
    }

    /// Adds a doc comment line.
    pub fn doc(mut self, text: impl Into<String>) -> Self {
        self.attrs.push(Attribute::doc(text));
        self
    }

    fn render(&self, in_trait: bool, out: &mut String) {
        self.attrs.render("    ", out);

        let mut params = Vec::with_capacity(self.params.len() + 1);
        match self.receiver {
            Receiver::Ref => params.push("&self".to_string()),
            Receiver::RefMut => params.push("&mut self".to_string()),
            Receiver::Owned => params.push("self".to_string()),
            Receiver::None => {}
        }
        params.extend(self.params.iter().map(|param| format!("{}: {}", param.name, param.ty)));

        let visibility = if in_trait { "" } else { self.visibility.prefix() };
        let asyncness = if self.is_async { "async " } else { "" };
        let returns = match &self.returns {
            Some(ty) if !ty.is_unit() => format!(" -> {ty}"),
            _ => String::new(),
        };
        out.push_str(&format!("    {visibility}{asyncness}fn {}({}){returns} {{\n", self.name, params.join(", ")));
        write_indented(&self.body, "        ", out);
        out.push_str("    }\n");
    }
}

/// One item inside an `impl` block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImplItem {
    Method(Method),
    /// `type Name = Type;`
    Type {
        name: String,
        ty: Type,
    },
    /// `const NAME: Type = value;`
    Const {
        name: String,
        ty: Type,
        value: String,
    },
    /// Any other item, written verbatim.
    Raw(String),
}

impl From<Method> for ImplItem {
    fn from(method: Method) -> Self {
        Self::Method(method)
    }
}

/// An `impl` block attached to a generated type: inherent (`impl User`) or
/// of a trait (`impl Display for User`).
///
/// ```ignore
/// ImplBlock::for_trait("TryFrom<&str>")
///     .assoc_type("Error", "String")
///     .method(
///         Method::function("try_from")
///             .param("value", "&str")
///             .returns("Result<Self, Self::Error>")
///             .body("Err(format!(\"cannot parse {value}\"))"),
///     );
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImplBlock {
    /// `None` for `impl Type`, the trait for `impl Trait for Type`.
    pub trait_path: Option<Type>,
    pub attrs: Attributes,
    pub items: Vec<ImplItem>,
}

impl ImplBlock {
    pub fn inherent() -> Self {
        Self::default()
    }

    pub fn for_trait(path: impl Into<Type>) -> Self {
        Self { trait_path: Some(path.into()), ..Self::default() }
    }

    pub fn method(mut self, method: Method) -> Self {
        self.items.push(ImplItem::Method(method));
        self
    }

    /// `type name = ty;`
    pub fn assoc_type(mut self, name: impl Into<String>, ty: impl Into<Type>) -> Self {
        self.items.push(ImplItem::Type { name: name.into(), ty: ty.into() });
        self
    }

    /// `const name: ty = value;`
    pub fn constant(mut self, name: impl Into<String>, ty: impl Into<Type>, value: impl ToString) -> Self {
        self.items.push(ImplItem::Const { name: name.into(), ty: ty.into(), value: value.to_string() });
        self
    }

    /// Any item, written verbatim.
    pub fn raw(mut self, item: impl ToString) -> Self {
        self.items.push(ImplItem::Raw(item.to_string()));
        self
    }

    pub fn attr(mut self, attribute: Attribute) -> Self {
        self.attrs.push(attribute);
        self
    }

    /// Adds an item to the block in place: `push(Method::new("label"))`.
    pub fn push(&mut self, item: impl Into<ImplItem>) {
        self.items.push(item.into());
    }

    pub fn is_inherent(&self) -> bool {
        self.trait_path.is_none()
    }

    /// Whether this implements `path`, compared as [`Type::is`] does.
    pub fn implements(&self, path: &str) -> bool {
        self.trait_path.as_ref().is_some_and(|trait_path| trait_path.is(path))
    }

    pub fn methods(&self) -> impl Iterator<Item = &Method> {
        self.items.iter().filter_map(|item| match item {
            ImplItem::Method(method) => Some(method),
            _ => None,
        })
    }

    pub fn method_mut(&mut self, name: &str) -> Option<&mut Method> {
        self.items.iter_mut().find_map(|item| match item {
            ImplItem::Method(method) if method.name == name => Some(method),
            _ => None,
        })
    }

    fn render(&self, type_name: &str, out: &mut String) {
        if self.items.is_empty() && self.trait_path.is_none() {
            return;
        }

        out.push('\n');
        self.attrs.render("", out);
        match &self.trait_path {
            Some(path) => out.push_str(&format!("impl {path} for {type_name} {{\n")),
            None => out.push_str(&format!("impl {type_name} {{\n")),
        }
        let in_trait = self.trait_path.is_some();
        for (index, item) in self.items.iter().enumerate() {
            if index > 0 {
                out.push('\n');
            }
            match item {
                ImplItem::Method(method) => method.render(in_trait, out),
                ImplItem::Type { name, ty } => out.push_str(&format!("    type {name} = {ty};\n")),
                ImplItem::Const { name, ty, value } => {
                    out.push_str(&format!("    const {name}: {ty} = {};\n", value.trim()))
                }
                ImplItem::Raw(item) => write_indented(item, "    ", out),
            }
        }
        out.push_str("}\n");
    }
}

/// The `impl` blocks of a generated type, written in order after it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Impls {
    blocks: Vec<ImplBlock>,
}

impl Impls {
    pub fn push(&mut self, block: ImplBlock) {
        self.blocks.push(block);
    }

    /// The type's inherent `impl` block, added empty on first use. Every
    /// method pushed through it shares that one block.
    pub fn inherent(&mut self) -> &mut ImplBlock {
        let index = match self.blocks.iter().position(ImplBlock::is_inherent) {
            Some(index) => index,
            None => {
                self.blocks.push(ImplBlock::inherent());
                self.blocks.len() - 1
            }
        };
        &mut self.blocks[index]
    }

    /// Whether a block implements `path`.
    pub fn implements(&self, path: &str) -> bool {
        self.blocks.iter().any(|block| block.implements(path))
    }

    /// The block that implements `path`.
    pub fn of_trait(&mut self, path: &str) -> Option<&mut ImplBlock> {
        self.blocks.iter_mut().find(|block| block.implements(path))
    }

    pub fn retain(&mut self, keep: impl FnMut(&ImplBlock) -> bool) {
        self.blocks.retain(keep);
    }

    pub fn iter(&self) -> std::slice::Iter<'_, ImplBlock> {
        self.blocks.iter()
    }

    pub fn iter_mut(&mut self) -> std::slice::IterMut<'_, ImplBlock> {
        self.blocks.iter_mut()
    }

    pub fn len(&self) -> usize {
        self.blocks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    pub(crate) fn render(&self, type_name: &str, out: &mut String) {
        for block in &self.blocks {
            block.render(type_name, out);
        }
    }
}

fn write_indented(text: &str, indent: &str, out: &mut String) {
    for line in text.trim().lines() {
        if line.trim().is_empty() {
            out.push('\n');
        } else {
            out.push_str(indent);
            out.push_str(line.trim_end());
            out.push('\n');
        }
    }
}
