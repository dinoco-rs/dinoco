use proc_macro::TokenStream;
use quote::{format_ident, quote};
use syn::{Data, DeriveInput, Field, Fields, GenericArgument, LitStr, PathArguments, Type, parse_macro_input};

#[proc_macro_derive(Entity, attributes(dinoco))]
pub fn derive_entity(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);

    match expand_entity(input) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

#[proc_macro_derive(DinocoEnum, attributes(dinoco))]
pub fn derive_dinoco_enum(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);

    match expand_dinoco_enum(input, EnumStorage::Native) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

/// An enum stored in a plain string column (`String` in the schema): it reads
/// like a `DinocoEnum` and is always written as a string, so it can replace a
/// `String` field through the transformer or be passed wherever a `String`
/// field takes a value.
#[proc_macro_derive(DinocoRuntimeEnum, attributes(dinoco))]
pub fn derive_dinoco_runtime_enum(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);

    match expand_dinoco_enum(input, EnumStorage::Runtime) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

/// How an enum's values reach the database.
#[derive(Clone, Copy, PartialEq, Eq)]
enum EnumStorage {
    /// A schema enum: written as `DinocoValue::Enum`, so PostgreSQL checks it
    /// against the native type of the same name.
    Native,
    /// A string column: written as `DinocoValue::String`.
    Runtime,
}

fn expand_dinoco_enum(input: DeriveInput, storage: EnumStorage) -> syn::Result<proc_macro2::TokenStream> {
    let derive = match storage {
        EnumStorage::Native => "DinocoEnum",
        EnumStorage::Runtime => "DinocoRuntimeEnum",
    };
    let name = input.ident;
    let Data::Enum(data) = input.data else {
        return Err(syn::Error::new_spanned(name, format!("{derive} can only be derived for enums")));
    };

    let mut variants = Vec::new();

    for variant in data.variants {
        if !matches!(variant.fields, Fields::Unit) {
            return Err(syn::Error::new_spanned(variant, format!("{derive} only supports unit variants")));
        }

        let mut value = None;
        for attr in &variant.attrs {
            if !attr.path().is_ident("dinoco") {
                continue;
            }

            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("value") {
                    value = Some(meta.value()?.parse::<LitStr>()?.value());
                    return Ok(());
                }

                Err(meta.error(format!("unknown {derive} variant attribute")))
            })?;
        }

        let ident = variant.ident;
        variants.push((ident.clone(), value.unwrap_or_else(|| ident.to_string())));
    }

    if variants.is_empty() {
        return Err(syn::Error::new_spanned(name, format!("{derive} requires at least one variant")));
    }

    let enum_name = name.to_string();
    let value_arms = variants.iter().map(|(variant, value)| match storage {
        EnumStorage::Native => quote! {
            #name::#variant => ::dinoco::DinocoValue::Enum(
                ::std::string::String::from(#enum_name),
                ::std::string::String::from(#value),
            ),
        },
        EnumStorage::Runtime => quote! {
            #name::#variant => ::dinoco::DinocoValue::String(::std::string::String::from(#value)),
        },
    });
    let display_arms = variants.iter().map(|(variant, value)| {
        quote! { #name::#variant => formatter.write_str(#value), }
    });
    let from_str_arms = variants.iter().map(|(variant, value)| {
        quote! { #value => ::core::result::Result::Ok(Self::#variant), }
    });
    let sqlite_arms = variants.iter().map(|(variant, value)| {
        quote! { #value => ::core::result::Result::Ok(Self::#variant), }
    });
    let postgres_arms = variants.iter().map(|(variant, value)| {
        quote! { #value => ::core::result::Result::Ok(Self::#variant), }
    });
    let mysql_arms = variants.iter().map(|(variant, value)| {
        let value = syn::LitByteStr::new(value.as_bytes(), variant.span());
        quote! { #value => return ::core::result::Result::Ok(Self::#variant), }
    });
    let runtime_impls = (storage == EnumStorage::Runtime).then(|| runtime_enum_impls(&name, &variants));

    Ok(quote! {
        impl ::core::fmt::Display for #name {
            fn fmt(
                &self,
                formatter: &mut ::core::fmt::Formatter<'_>,
            ) -> ::core::fmt::Result {
                match self {
                    #(#display_arms)*
                }
            }
        }

        impl ::core::str::FromStr for #name {
            type Err = ::std::string::String;

            fn from_str(
                value: &str,
            ) -> ::core::result::Result<
                Self,
                <Self as ::core::str::FromStr>::Err,
            > {
                match value {
                    #(#from_str_arms)*
                    _ => ::core::result::Result::Err(::std::format!(
                        "unknown value `{}` for enum `{}`",
                        value,
                        #enum_name,
                    )),
                }
            }
        }

        impl ::core::convert::TryFrom<&str> for #name {
            type Error = ::std::string::String;

            fn try_from(
                value: &str,
            ) -> ::core::result::Result<
                Self,
                <Self as ::core::convert::TryFrom<&str>>::Error,
            > {
                <Self as ::core::str::FromStr>::from_str(value)
            }
        }

        impl ::core::convert::TryFrom<::std::string::String> for #name {
            type Error = ::std::string::String;

            fn try_from(
                value: ::std::string::String,
            ) -> ::core::result::Result<
                Self,
                <Self as ::core::convert::TryFrom<::std::string::String>>::Error,
            > {
                <Self as ::core::convert::TryFrom<&str>>::try_from(value.as_str())
            }
        }

        impl ::core::convert::From<&#name> for ::dinoco::DinocoValue {
            fn from(value: &#name) -> Self {
                match value {
                    #(#value_arms)*
                }
            }
        }

        impl ::core::convert::From<#name> for ::dinoco::DinocoValue {
            fn from(value: #name) -> Self {
                ::dinoco::DinocoValue::from(&value)
            }
        }

        impl ::dinoco::IntoUpdateValue<#name> for #name {
            fn into_update_value(self) -> ::dinoco::DinocoValue {
                ::dinoco::DinocoValue::from(&self)
            }
        }

        impl ::dinoco::IntoUpdateValue<#name> for &#name {
            fn into_update_value(self) -> ::dinoco::DinocoValue {
                ::dinoco::DinocoValue::from(self)
            }
        }

        ::dinoco::__dinoco_sqlite! {
            impl ::dinoco::rusqlite::types::FromSql for #name {
                fn column_result(
                    value: ::dinoco::rusqlite::types::ValueRef<'_>,
                ) -> ::dinoco::rusqlite::types::FromSqlResult<Self> {
                    match value.as_str()? {
                        #(#sqlite_arms)*
                        _ => ::core::result::Result::Err(
                            ::dinoco::rusqlite::types::FromSqlError::InvalidType,
                        ),
                    }
                }
            }
        }

        ::dinoco::__dinoco_postgres! {
            impl<'a> ::dinoco::tokio_postgres::types::FromSql<'a> for #name {
                fn from_sql(
                    _ty: &::dinoco::tokio_postgres::types::Type,
                    raw: &'a [u8],
                ) -> ::core::result::Result<
                    Self,
                    ::std::boxed::Box<dyn ::std::error::Error + Sync + Send>,
                > {
                    let value = ::core::str::from_utf8(raw)?;
                    match value {
                        #(#postgres_arms)*
                        _ => ::core::result::Result::Err(
                            ::std::format!("unknown enum value `{}`", value).into(),
                        ),
                    }
                }

                fn accepts(ty: &::dinoco::tokio_postgres::types::Type) -> bool {
                    matches!(ty.kind(), ::dinoco::tokio_postgres::types::Kind::Enum(_))
                        || <::std::string::String as ::dinoco::tokio_postgres::types::FromSql>::accepts(ty)
                }
            }
        }

        ::dinoco::__dinoco_mysql! {
            impl ::dinoco::mysql_common::prelude::FromValue for #name {
                type Intermediate = Self;
            }
        }

        ::dinoco::__dinoco_pluck_column!(#name);

        ::dinoco::__dinoco_mysql! {
            impl ::core::convert::TryFrom<::dinoco::mysql_async::Value> for #name {
                type Error = ::dinoco::mysql_common::value::convert::FromValueError;

                fn try_from(
                    value: ::dinoco::mysql_async::Value,
                ) -> ::core::result::Result<
                    Self,
                    ::dinoco::mysql_common::value::convert::FromValueError,
                > {
                    if let ::dinoco::mysql_async::Value::Bytes(bytes) = &value {
                        match bytes.as_slice() {
                            #(#mysql_arms)*
                            _ => {}
                        }
                    }

                    ::core::result::Result::Err(::dinoco::mysql_common::value::convert::FromValueError(value))
                }
            }
        }

        #runtime_impls
    })
}

/// What `DinocoRuntimeEnum` adds on top of `DinocoEnum`: the
/// `dinoco::DinocoRuntimeEnum` trait, and conversions that let the enum be
/// passed wherever a `String` field takes a value.
fn runtime_enum_impls(name: &syn::Ident, variants: &[(syn::Ident, String)]) -> proc_macro2::TokenStream {
    let as_str_arms = variants.iter().map(|(variant, value)| {
        quote! { #name::#variant => #value, }
    });
    let from_column_arms = variants.iter().map(|(variant, value)| {
        quote! { #value => ::core::option::Option::Some(Self::#variant), }
    });

    quote! {
        impl ::dinoco::DinocoRuntimeEnum for #name {
            fn as_str(&self) -> &'static str {
                match self {
                    #(#as_str_arms)*
                }
            }

            fn from_column(value: &str) -> ::core::option::Option<Self> {
                match value {
                    #(#from_column_arms)*
                    _ => ::core::option::Option::None,
                }
            }
        }

        impl ::core::convert::From<&#name> for ::std::string::String {
            fn from(value: &#name) -> Self {
                ::std::string::String::from(<#name as ::dinoco::DinocoRuntimeEnum>::as_str(value))
            }
        }

        impl ::core::convert::From<#name> for ::std::string::String {
            fn from(value: #name) -> Self {
                ::std::string::String::from(&value)
            }
        }

        impl ::dinoco::IntoUpdateValue<::std::string::String> for #name {
            fn into_update_value(self) -> ::dinoco::DinocoValue {
                ::dinoco::DinocoValue::from(&self)
            }
        }

        impl ::dinoco::IntoUpdateValue<::std::string::String> for &#name {
            fn into_update_value(self) -> ::dinoco::DinocoValue {
                ::dinoco::DinocoValue::from(self)
            }
        }

        impl ::dinoco::IntoUpdateValue<::core::option::Option<::std::string::String>> for #name {
            fn into_update_value(self) -> ::dinoco::DinocoValue {
                ::dinoco::DinocoValue::from(&self)
            }
        }

        impl ::dinoco::IntoUpdateValue<::core::option::Option<::std::string::String>> for &#name {
            fn into_update_value(self) -> ::dinoco::DinocoValue {
                ::dinoco::DinocoValue::from(self)
            }
        }

        impl ::dinoco::IntoUpdateValue<::core::option::Option<#name>> for #name {
            fn into_update_value(self) -> ::dinoco::DinocoValue {
                ::dinoco::DinocoValue::from(&self)
            }
        }

        impl ::dinoco::IntoUpdateValue<::core::option::Option<#name>> for &#name {
            fn into_update_value(self) -> ::dinoco::DinocoValue {
                ::dinoco::DinocoValue::from(self)
            }
        }
    }
}

/// A struct stored in a column of another type: a newtype (`struct
/// Amount(i64)`, read back through `TryFrom<i64>`), a serde type in a `Json`
/// column (`#[dinoco(json)]`), or any struct with `#[dinoco(column = i64)]`
/// (written through `From<&Self> for i64`, read through `TryFrom<i64>`).
#[proc_macro_derive(DinocoRuntimeStruct, attributes(dinoco))]
pub fn derive_dinoco_runtime_struct(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);

    match expand_dinoco_runtime_struct(input) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

/// How a runtime struct maps to its column.
enum StructColumn {
    /// The single field of a tuple struct.
    Newtype(Type),
    /// `#[dinoco(json)]`: `serde_json::Value`, through serde.
    Json,
    /// `#[dinoco(column = Type)]`: `From<&Self>` and `TryFrom<Type>`.
    Explicit(Type),
}

fn expand_dinoco_runtime_struct(input: DeriveInput) -> syn::Result<proc_macro2::TokenStream> {
    let name = input.ident;
    if !input.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(input.generics, "DinocoRuntimeStruct does not support generic structs"));
    }
    let Data::Struct(data) = input.data else {
        return Err(syn::Error::new_spanned(name, "DinocoRuntimeStruct can only be derived for structs"));
    };

    let mut column = None;
    for attr in &input.attrs {
        if !attr.path().is_ident("dinoco") {
            continue;
        }

        attr.parse_nested_meta(|meta| {
            if column.is_some() {
                return Err(meta.error("DinocoRuntimeStruct takes one of #[dinoco(json)] or #[dinoco(column = ...)]"));
            }
            if meta.path.is_ident("json") {
                column = Some(StructColumn::Json);
                return Ok(());
            }
            if meta.path.is_ident("column") {
                column = Some(StructColumn::Explicit(meta.value()?.parse::<Type>()?));
                return Ok(());
            }

            Err(meta.error("unknown DinocoRuntimeStruct attribute; expected `json` or `column = <type>`"))
        })?;
    }

    let column = match column {
        Some(column) => column,
        None => match &data.fields {
            Fields::Unnamed(fields) if fields.unnamed.len() == 1 => {
                StructColumn::Newtype(fields.unnamed.first().expect("one field").ty.clone())
            }
            _ => {
                return Err(syn::Error::new_spanned(
                    name,
                    "DinocoRuntimeStruct needs a newtype (`struct Amount(i64)`), #[dinoco(json)] or \
                     #[dinoco(column = <type>)]",
                ));
            }
        },
    };

    let struct_name = name.to_string();
    let (column_ty, to_column, from_column) = match &column {
        StructColumn::Newtype(ty) => (
            quote! { #ty },
            quote! { ::core::clone::Clone::clone(&self.0) },
            quote! {
                <Self as ::core::convert::TryFrom<#ty>>::try_from(column)
                    .map_err(|error| ::std::string::ToString::to_string(&error))
            },
        ),
        StructColumn::Explicit(ty) => (
            quote! { #ty },
            quote! { <#ty as ::core::convert::From<&Self>>::from(self) },
            quote! {
                <Self as ::core::convert::TryFrom<#ty>>::try_from(column)
                    .map_err(|error| ::std::string::ToString::to_string(&error))
            },
        ),
        StructColumn::Json => (
            quote! { ::dinoco::serde_json::Value },
            quote! {
                ::dinoco::serde_json::to_value(self).unwrap_or_else(|error| {
                    ::core::panic!("`{}` could not be serialized to JSON: {}", #struct_name, error)
                })
            },
            quote! {
                ::dinoco::serde_json::from_value(column)
                    .map_err(|error| ::std::format!("`{}` could not be read from JSON: {}", #struct_name, error))
            },
        ),
    };

    Ok(quote! {
        impl ::dinoco::DinocoRuntimeStruct for #name {
            type Column = #column_ty;

            fn to_column(&self) -> #column_ty {
                #to_column
            }

            fn from_column(column: #column_ty) -> ::core::result::Result<Self, ::std::string::String> {
                #from_column
            }
        }

        impl ::core::convert::From<&#name> for ::dinoco::DinocoValue {
            fn from(value: &#name) -> Self {
                ::dinoco::DinocoValue::from(<#name as ::dinoco::DinocoRuntimeStruct>::to_column(value))
            }
        }

        impl ::core::convert::From<#name> for ::dinoco::DinocoValue {
            fn from(value: #name) -> Self {
                ::dinoco::DinocoValue::from(&value)
            }
        }

        impl ::dinoco::IntoUpdateValue<#name> for #name {
            fn into_update_value(self) -> ::dinoco::DinocoValue {
                ::dinoco::DinocoValue::from(&self)
            }
        }

        impl ::dinoco::IntoUpdateValue<#name> for &#name {
            fn into_update_value(self) -> ::dinoco::DinocoValue {
                ::dinoco::DinocoValue::from(self)
            }
        }

        impl ::dinoco::IntoUpdateValue<::core::option::Option<#name>> for #name {
            fn into_update_value(self) -> ::dinoco::DinocoValue {
                ::dinoco::DinocoValue::from(&self)
            }
        }

        impl ::dinoco::IntoUpdateValue<::core::option::Option<#name>> for &#name {
            fn into_update_value(self) -> ::dinoco::DinocoValue {
                ::dinoco::DinocoValue::from(self)
            }
        }

        ::dinoco::__dinoco_sqlite! {
            impl ::dinoco::rusqlite::types::FromSql for #name {
                fn column_result(
                    value: ::dinoco::rusqlite::types::ValueRef<'_>,
                ) -> ::dinoco::rusqlite::types::FromSqlResult<Self> {
                    let column = <#column_ty as ::dinoco::rusqlite::types::FromSql>::column_result(value)?;
                    <Self as ::dinoco::DinocoRuntimeStruct>::from_column(column)
                        .map_err(|error| ::dinoco::rusqlite::types::FromSqlError::Other(error.into()))
                }
            }
        }

        ::dinoco::__dinoco_postgres! {
            impl<'a> ::dinoco::tokio_postgres::types::FromSql<'a> for #name {
                fn from_sql(
                    ty: &::dinoco::tokio_postgres::types::Type,
                    raw: &'a [u8],
                ) -> ::core::result::Result<
                    Self,
                    ::std::boxed::Box<dyn ::std::error::Error + Sync + Send>,
                > {
                    let column = <#column_ty as ::dinoco::tokio_postgres::types::FromSql<'a>>::from_sql(ty, raw)?;
                    <Self as ::dinoco::DinocoRuntimeStruct>::from_column(column).map_err(::core::convert::Into::into)
                }

                fn accepts(ty: &::dinoco::tokio_postgres::types::Type) -> bool {
                    <#column_ty as ::dinoco::tokio_postgres::types::FromSql<'a>>::accepts(ty)
                }
            }
        }

        ::dinoco::__dinoco_mysql! {
            impl ::dinoco::mysql_common::prelude::FromValue for #name {
                type Intermediate = Self;
            }

            impl ::core::convert::TryFrom<::dinoco::mysql_async::Value> for #name {
                type Error = ::dinoco::mysql_common::value::convert::FromValueError;

                fn try_from(
                    value: ::dinoco::mysql_async::Value,
                ) -> ::core::result::Result<
                    Self,
                    ::dinoco::mysql_common::value::convert::FromValueError,
                > {
                    let column = <#column_ty as ::dinoco::mysql_common::prelude::FromValue>::from_value_opt(value)?;
                    <Self as ::dinoco::DinocoRuntimeStruct>::from_column(column).map_err(|_| {
                        ::dinoco::mysql_common::value::convert::FromValueError(::dinoco::mysql_async::Value::NULL)
                    })
                }
            }
        }

        ::dinoco::__dinoco_pluck_column!(#name);
    })
}

#[proc_macro_derive(EntityExtend, attributes(extend))]
pub fn derive_entity_extend(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);

    match expand_entity_extend(input) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

#[proc_macro_derive(Extend, attributes(extend))]
pub fn derive_extend(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);

    match expand_entity_extend(input) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

fn expand_entity(input: DeriveInput) -> syn::Result<proc_macro2::TokenStream> {
    let name = input.ident;
    let entity_attributes = parse_entity_attributes(&input.attrs)?;
    let table_name = entity_attributes.table_name.ok_or_else(|| {
        syn::Error::new_spanned(&name, "Entity requires #[dinoco(table_name = \"...\")] on the struct")
    })?;
    let databases = entity_attributes.databases;

    let Data::Struct(data) = input.data else {
        return Err(syn::Error::new_spanned(name, "Entity can only be derived for structs"));
    };

    let Fields::Named(fields) = data.fields else {
        return Err(syn::Error::new_spanned(name, "Entity only supports structs with named fields"));
    };

    let where_name = format_ident!("{}Where", name);
    let order_by_name = format_ident!("{}OrderBy", name);
    let include_name = format_ident!("{}Include", name);
    let update_name = format_ident!("{}Update", name);
    let count_name = format_ident!("{}Count", name);
    let count_include_name = format_ident!("{}CountInclude", name);
    let parent_snake = to_snake_case(&name.to_string());

    let mut scalar_fields = Vec::new();
    let mut relations = Vec::new();
    let mut many_to_many_keys = Vec::new();

    for field in fields.named.iter() {
        let parsed = ParsedField::new(field, &parent_snake)?;
        if parsed.updated_at && (parsed.kind != FieldKind::Scalar || updated_at_operation(&parsed.ty).is_none()) {
            return Err(syn::Error::new_spanned(
                field,
                "#[dinoco(updated_at)] requires a DateTime<Utc> or NaiveDate field (optionally wrapped in Option)",
            ));
        }

        match parsed.kind {
            FieldKind::Scalar => scalar_fields.push(parsed),
            FieldKind::HasMany | FieldKind::BelongsTo | FieldKind::HasOne => relations.push(parsed),
            FieldKind::ManyToManyKey => many_to_many_keys.push(parsed),
            FieldKind::Extra => {}
        }
    }

    let field_names = scalar_fields.iter().map(|field| {
        let name = &field.name;
        quote! { #name }
    });

    let updated_at_fields = scalar_fields.iter().filter(|field| field.updated_at).map(|field| {
        let name = &field.name;
        let constructor = updated_at_operation(&field.ty).unwrap_or_else(|| format_ident!("timestamp"));
        quote! { ::dinoco::UpdatedAtField::#constructor(#name) }
    });

    let where_fields = scalar_fields.iter().map(|field| {
        let ident = &field.ident;
        let ty = &field.ty;
        if !field.fulltext.is_empty() {
            quote! { pub #ident: ::dinoco::Field<#ty, ::dinoco::FullTextField> }
        } else {
            quote! { pub #ident: ::dinoco::Field<#ty> }
        }
    });

    let where_defaults = scalar_fields.iter().map(|field| {
        let ident = &field.ident;
        let name = &field.name;
        if field.fulltext.is_empty() {
            quote! { #ident: ::dinoco::Field::new(#name) }
        } else {
            let fields = field.fulltext.iter().map(|field| LitStr::new(field, ident.span()));
            quote! { #ident: ::dinoco::Field::new_fulltext(#name, &[#(#fields),*]) }
        }
    });

    let order_by_fields = scalar_fields.iter().map(|field| {
        let ident = &field.ident;
        quote! { pub #ident: ::dinoco::OrderBy }
    });

    let order_by_defaults = scalar_fields.iter().map(|field| {
        let ident = &field.ident;
        let name = &field.name;
        quote! { #ident: ::dinoco::OrderBy::new(#name) }
    });

    let update_fields = scalar_fields.iter().map(|field| {
        let ident = &field.ident;
        let ty = &field.ty;
        quote! { pub #ident: ::dinoco::UpdateField<#ty> }
    });

    let update_defaults = scalar_fields.iter().map(|field| {
        let ident = &field.ident;
        let name = &field.name;
        quote! { #ident: ::dinoco::UpdateField::new(#name) }
    });

    let many_to_many_where_fields = many_to_many_keys.iter().map(|field| {
        let ident = &field.ident;
        let ty = option_inner(&field.ty).unwrap_or(&field.ty);
        quote! { pub #ident: ::dinoco::ManyToManyKeyField<#ty> }
    });

    let many_to_many_where_defaults = many_to_many_keys.iter().map(|field| {
        let ident = &field.ident;
        let name = &field.name;
        let join_table = field.join_table.as_deref().expect("many-to-many join table");
        let parent_field = field.parent_field.as_deref().expect("many-to-many parent field");
        let join_parent_field = field.join_parent_field.as_deref().expect("many-to-many parent join field");
        let join_child_field = field.join_child_field.as_deref().expect("many-to-many child join field");
        quote! {
            #ident: ::dinoco::ManyToManyKeyField::new(
                #name,
                #join_table,
                #parent_field,
                #join_parent_field,
                #join_child_field,
            )
        }
    });

    let many_to_many_update_fields = many_to_many_keys.iter().map(|field| {
        let ident = &field.ident;
        let ty = option_inner(&field.ty).unwrap_or(&field.ty);
        quote! { pub #ident: ::dinoco::ManyToManyUpdateField<#ty> }
    });

    let many_to_many_update_defaults = many_to_many_keys.iter().map(|field| {
        let ident = &field.ident;
        let name = &field.name;
        let join_table = field.join_table.as_deref().expect("many-to-many join table");
        let parent_field = field.parent_field.as_deref().expect("many-to-many parent field");
        let join_parent_field = field.join_parent_field.as_deref().expect("many-to-many parent join field");
        let join_child_field = field.join_child_field.as_deref().expect("many-to-many child join field");
        quote! {
            #ident: ::dinoco::ManyToManyUpdateField::new(
                #name,
                #join_table,
                #parent_field,
                #join_parent_field,
                #join_child_field,
            )
        }
    });

    let count_relation_fields = relations.iter().filter(|field| field.kind == FieldKind::HasMany).map(|field| {
        let ident = &field.ident;
        quote! { pub #ident: ::core::option::Option<i64> }
    });

    let count_relation_defaults = relations.iter().filter(|field| field.kind == FieldKind::HasMany).map(|field| {
        let ident = &field.ident;
        quote! { #ident: ::core::default::Default::default() }
    });

    let relation_where_fields = relations.iter().map(|field| {
        let ident = &field.ident;
        let target = field.target_ty.as_ref().expect("relation target");

        if field.kind == FieldKind::HasMany {
            quote! { pub #ident: ::dinoco::RelationField<#target, ::dinoco::ListRelation> }
        } else {
            quote! { pub #ident: ::dinoco::RelationField<#target> }
        }
    });

    let relation_where_defaults = relations.iter().map(|field| {
        let ident = &field.ident;
        let (parent_field, child_field) = relation_keys(field, &scalar_fields, &parent_snake);

        if let Some((join_table, join_parent_field, join_child_field)) = many_to_many_join(field) {
            quote! {
                #ident: ::dinoco::RelationField::many_to_many(
                    #table_name,
                    #parent_field,
                    #child_field,
                    #join_table,
                    #join_parent_field,
                    #join_child_field,
                )
            }
        } else {
            quote! { #ident: ::dinoco::RelationField::new(#table_name, #parent_field, #child_field) }
        }
    });

    let count_methods = relations.iter().filter(|field| field.kind == FieldKind::HasMany).map(|field| {
        let ident = &field.ident;
        let relation_name = &field.name;
        let target = field.target_ty.as_ref().expect("relation target");
        let (references, child_field) = relation_keys(field, &scalar_fields, &parent_snake);

        if let Some((join_table, join_parent_field, join_child_field)) = many_to_many_join(field) {
            quote! {
                pub fn #ident(&self) -> ::dinoco::RelationCount<#name, #target> {
                    ::dinoco::RelationCount::<#name, #target>::many_to_many(
                        #relation_name,
                        #references,
                        #child_field,
                        #join_table,
                        #join_parent_field,
                        #join_child_field,
                    )
                }
            }
        } else {
            quote! {
                pub fn #ident(&self) -> ::dinoco::RelationCount<#name, #target> {
                    ::dinoco::RelationCount::<#name, #target>::new(#relation_name, #references, #child_field)
                }
            }
        }
    });

    let count_apply_arms = relations.iter().filter(|field| field.kind == FieldKind::HasMany).map(|field| {
        let relation_name = &field.name;
        let ident = &field.ident;

        quote! {
            #relation_name => {
                self.#ident = ::core::option::Option::Some(count);
            }
        }
    });

    let count_apply_impl = quote! {
        impl ::dinoco::DinocoRelationCountApply for #count_name {
            fn dinoco_apply_count(&mut self, relation: &'static str, count: i64) {
                match relation {
                    #(#count_apply_arms)*
                    _ => {}
                }
            }
        }
    };

    // Columns are selected in field order, so each lookup confirms one name
    // and only scans the row when the statement was written by hand.
    let row_initializers = scalar_fields
        .iter()
        .enumerate()
        .map(|(index, field)| {
            let ident = &field.ident;
            let name = &field.name;
            quote! { #ident: row.get(::dinoco::sqlite_column(row, #index, #name)?).ok()? }
        })
        .collect::<Vec<_>>();

    let postgres_row_initializers = scalar_fields
        .iter()
        .enumerate()
        .map(|(index, field)| {
            let ident = &field.ident;
            let name = &field.name;
            let value = postgres_row_value(
                &field.ty,
                field.is_option,
                quote! { ::dinoco::postgres_column(row, #index, #name)? },
            );
            quote! { #ident: #value }
        })
        .collect::<Vec<_>>();

    let mysql_row_initializers = scalar_fields
        .iter()
        .enumerate()
        .map(|(index, field)| {
            let ident = &field.ident;
            let name = &field.name;
            let value = mysql_row_value(&field.ty, field.is_option, quote! { index });
            quote! {
                #ident: {
                    let index = ::dinoco::mysql_column(&row, #index, #name)?;
                    #value
                }
            }
        })
        .collect::<Vec<_>>();

    let relation_initializers = relations
        .iter()
        .map(|field| {
            let ident = &field.ident;
            quote! { #ident: ::core::default::Default::default() }
        })
        .collect::<Vec<_>>();

    let many_to_many_key_initializers = many_to_many_keys
        .iter()
        .map(|field| {
            let ident = &field.ident;
            quote! { #ident: ::core::option::Option::None }
        })
        .collect::<Vec<_>>();

    let watch_impl = if entity_attributes.watch_changes {
        let postgres_watch_initializers = scalar_fields.iter().enumerate().map(|(index, field)| {
            let ident = &field.ident;
            let name = &field.name;
            let column = quote! { row.column(#index, #name)? };
            let value = if !is_datetime(option_inner(&field.ty).unwrap_or(&field.ty)) {
                quote! { row.get(#column)? }
            } else if field.is_option {
                quote! { row.optional_datetime_at(#column)? }
            } else {
                quote! { row.datetime_at(#column)? }
            };
            quote! { #ident: #value }
        });

        quote! {
            ::dinoco::__dinoco_watch! {
                impl ::dinoco::DinocoWatch for #name {
                    ::dinoco::__dinoco_postgres! {
                        fn from_postgres_watch_row(
                            row: &::dinoco::PostgresWatchRow,
                        ) -> ::core::option::Option<Self> {
                            ::core::option::Option::Some(Self {
                                #(#postgres_watch_initializers,)*
                                #(#relation_initializers,)*
                                #(#many_to_many_key_initializers,)*
                            })
                        }
                    }
                }
            }
        }
    } else {
        quote! {}
    };

    let field_slot_arms = scalar_fields.iter().map(|field| {
        let ident = &field.ident;
        let name = &field.name;
        quote! { #name => ::core::option::Option::Some(&mut self.#ident as &mut dyn ::core::any::Any), }
    });

    let relation_value_arms = scalar_fields.iter().map(|field| {
        let ident = &field.ident;
        let name = &field.name;

        if field.is_option {
            quote! { #name => self.#ident.as_ref().map(::core::convert::Into::into), }
        } else {
            quote! { #name => ::core::option::Option::Some((&self.#ident).into()), }
        }
    });

    let include_methods = relations.iter().map(|field| {
        let ident = &field.ident;
        let relation_name = &field.name;
        let target = field.target_ty.as_ref().expect("relation target");
        let (parent_field, child_field) = relation_keys(field, &scalar_fields, &parent_snake);

        match field.kind {
            FieldKind::HasMany => {
                if let Some((join_table, join_parent_field, join_child_field)) = many_to_many_join(field) {
                    quote! {
                        pub fn #ident(&self) -> ::dinoco::HasMany<#name, #target> {
                            ::dinoco::HasMany::many_to_many(
                                #relation_name,
                                #parent_field,
                                #child_field,
                                #join_table,
                                #join_parent_field,
                                #join_child_field,
                            )
                        }
                    }
                } else {
                    quote! {
                        pub fn #ident(&self) -> ::dinoco::HasMany<#name, #target> {
                            ::dinoco::HasMany::new(#relation_name, #parent_field, #child_field)
                        }
                    }
                }
            }
            FieldKind::BelongsTo | FieldKind::HasOne => quote! {
                pub fn #ident(&self) -> ::dinoco::BelongsTo<#name, #target> {
                    ::dinoco::BelongsTo::new(#relation_name, #parent_field, #child_field)
                }
            },
            FieldKind::Scalar | FieldKind::ManyToManyKey | FieldKind::Extra => quote! {},
        }
    });

    let relation_groups = group_relations_by_target(&relations);
    let relation_apply_impls = relation_groups.iter().map(|(target, fields)| {
        let many_arms = fields.iter().filter(|field| field.kind == FieldKind::HasMany).map(|field| {
            let relation_name = &field.name;
            let ident = &field.ident;
            quote! { #relation_name => self.#ident = values, }
        });
        let one_arms =
            fields.iter().filter(|field| matches!(field.kind, FieldKind::BelongsTo | FieldKind::HasOne)).map(|field| {
                let relation_name = &field.name;
                let ident = &field.ident;
                if field.boxed_relation {
                    quote! { #relation_name => self.#ident = value.map(::std::boxed::Box::new), }
                } else {
                    quote! { #relation_name => self.#ident = value, }
                }
            });

        quote! {
            impl ::dinoco::DinocoRelationApply<#target> for #name {
                fn dinoco_apply_many(&mut self, relation: &'static str, values: ::std::vec::Vec<#target>) {
                    match relation {
                        #(#many_arms)*
                        _ => {}
                    }
                }

                fn dinoco_apply_one(&mut self, relation: &'static str, value: ::core::option::Option<#target>) {
                    match relation {
                        #(#one_arms)*
                        _ => {}
                    }
                }
            }
        }
    });

    let insert_fields = scalar_fields
        .iter()
        .filter(|field| field.auto_generate != Some(AutoGenerate::Autoincrement))
        .collect::<Vec<_>>();

    let insert_field_names = insert_fields.iter().map(|field| {
        let name = &field.name;
        quote! { #name }
    });

    let insert_values = insert_fields.iter().map(|field| {
        let ident = &field.ident;

        if field.is_option {
            quote! {
                match &self.#ident {
                    ::core::option::Option::Some(value) => ::core::convert::Into::into(value),
                    ::core::option::Option::None => ::dinoco::DinocoValue::Null,
                }
            }
        } else {
            quote! { ::core::convert::Into::into(&self.#ident) }
        }
    });

    // Owned strings, bytes and JSON are moved out of the model; every other
    // value is converted from a reference, as `dinoco_insert_values` does.
    let into_insert_values = insert_fields.iter().map(|field| {
        let ident = &field.ident;
        let inner = option_inner(&field.ty).unwrap_or(&field.ty);

        if !is_movable_value(inner) {
            return if field.is_option {
                quote! {
                    match &self.#ident {
                        ::core::option::Option::Some(value) => ::core::convert::Into::into(value),
                        ::core::option::Option::None => ::dinoco::DinocoValue::Null,
                    }
                }
            } else {
                quote! { ::core::convert::Into::into(&self.#ident) }
            };
        }

        if field.is_option {
            quote! {
                match ::core::mem::take(&mut self.#ident) {
                    ::core::option::Option::Some(value) => ::dinoco::DinocoValue::from(value),
                    ::core::option::Option::None => ::dinoco::DinocoValue::Null,
                }
            }
        } else {
            quote! { ::dinoco::DinocoValue::from(::core::mem::take(&mut self.#ident)) }
        }
    });

    let into_insert_model_steps = scalar_fields.iter().filter_map(|field| {
        let ident = &field.ident;

        match field.auto_generate {
            Some(AutoGenerate::Uuid) if is_string(&field.ty) => Some(quote! {
                if self.#ident.is_empty() {
                    self.#ident = ::dinoco::new_uuid();
                }
            }),
            Some(AutoGenerate::Snowflake) => {
                let ty = &field.ty;
                Some(quote! {
                    if self.#ident == <#ty as ::core::default::Default>::default() {
                        self.#ident = ::dinoco::new_snowflake_id();
                    }
                })
            }
            Some(AutoGenerate::Uuid) => {
                let value = default_field_value(field);
                Some(quote! { self.#ident = #value; })
            }
            Some(AutoGenerate::Autoincrement) | None => None,
        }
    });

    let reset_relations = relations.iter().map(|field| {
        let ident = &field.ident;
        quote! { self.#ident = ::core::default::Default::default(); }
    });

    let reset_many_to_many_keys = many_to_many_keys.iter().map(|field| {
        let ident = &field.ident;
        quote! { self.#ident = ::core::option::Option::None; }
    });

    let identity_fields = {
        let primary_fields = scalar_fields.iter().filter(|field| field.primary_key).collect::<Vec<_>>();

        if primary_fields.is_empty() { scalar_fields.iter().collect::<Vec<_>>() } else { primary_fields }
    };

    let insert_identity_conditions = identity_fields.iter().map(|field| {
        let ident = &field.ident;
        let name = &field.name;

        if field.is_option {
            quote! {
                match &self.#ident {
                    ::core::option::Option::Some(value) => ::dinoco::FindWhere::Eq(#name, ::core::convert::Into::into(value)),
                    ::core::option::Option::None => ::dinoco::FindWhere::Null(#name),
                }
            }
        } else {
            quote! { ::dinoco::FindWhere::Eq(#name, ::core::convert::Into::into(&self.#ident)) }
        }
    });

    let insert_model_scalar_initializers = scalar_fields.iter().map(|field| {
        let ident = &field.ident;
        let value = insert_model_field_value(field);

        quote! { #ident: #value }
    });

    let default_scalar_initializers = scalar_fields.iter().map(|field| {
        let ident = &field.ident;
        let value = default_field_value(field);
        quote! { #ident: #value }
    });

    let new_params = scalar_fields.iter().filter(|field| field.is_required_new_param()).map(|field| {
        let ident = &field.ident;
        let ty = &field.ty;
        quote! { #ident: #ty }
    });

    let new_scalar_initializers = scalar_fields.iter().map(|field| {
        let ident = &field.ident;

        if field.is_required_new_param() {
            quote! { #ident }
        } else {
            let value = default_field_value(field);
            quote! { #ident: #value }
        }
    });

    let insert_nested_relations =
        relations.iter().filter(|field| should_insert_nested_relation(field, &scalar_fields)).collect::<Vec<_>>();

    let insert_nested_steps = insert_nested_relations.iter().filter_map(|field| {
        let ident = &field.ident;
        let ty = &field.ty;
        let bind_relation = field.relation_name.clone().or_else(|| field.foreign_key.clone()).unwrap_or_else(|| {
            if matches!(field.kind, FieldKind::HasMany | FieldKind::HasOne) {
                format!("{parent_snake}_id")
            } else {
                field.name.clone()
            }
        });

        if let Some(inner) = vec_inner(ty) {
            Some(quote! {
                let mut nested_items = ::std::vec::Vec::new();

                for value in &self.#ident {
                    let mut item = <#inner as ::dinoco::InsertPayload<#inner>>::dinoco_insert_model(value);
                    <#inner as ::dinoco::DinocoBelongsTo<#name>>::dinoco_bind_parent_relation(
                        &mut item,
                        #bind_relation,
                        parent,
                    );
                    nested_items.push(item);
                }

                if !nested_items.is_empty() {
                    ::dinoco::execute_insert_payloads::<#inner, #inner, #inner, C>(&nested_items, client).await?;
                }
            })
        } else {
            let inner = field.target_ty.as_ref()?;

            Some(quote! {
                if let ::core::option::Option::Some(value) = &self.#ident {
                    let mut item = <#inner as ::dinoco::InsertPayload<#inner>>::dinoco_insert_model(value);
                    <#inner as ::dinoco::DinocoBelongsTo<#name>>::dinoco_bind_parent_relation(
                        &mut item,
                        #bind_relation,
                        parent,
                    );
                    ::dinoco::execute_insert_payloads::<#inner, #inner, #inner, C>(&[item], client).await?;
                }
            })
        }
    });

    let many_to_many_insert_steps = many_to_many_keys.iter().map(|field| {
        let ident = &field.ident;
        let field_name = &field.name;
        let join_table = field.join_table.as_deref().expect("many-to-many join table");
        let parent_field = field.parent_field.as_deref().expect("many-to-many parent field");
        let join_parent_field = field.join_parent_field.as_deref().expect("many-to-many parent join field");
        let join_child_field = field.join_child_field.as_deref().expect("many-to-many child join field");

        quote! {
            if let ::core::option::Option::Some(value) = &self.#ident {
                let parent_value = <#name as ::dinoco::DinocoRelationValue>::dinoco_relation_value(
                    parent,
                    #parent_field,
                )
                .ok_or_else(|| {
                    ::dinoco::anyhow::anyhow!(
                        "many-to-many key '{}' could not read parent field '{}'",
                        #field_name,
                        #parent_field,
                    )
                })?;
                let query = ::dinoco::InsertQuery {
                    table: #join_table,
                    fields: ::std::vec![#join_parent_field, #join_child_field],
                    rows: ::std::vec![::std::vec![parent_value, ::core::convert::Into::into(value)]],
                    returning: ::core::option::Option::None,
                    on_conflict_do_nothing: ::core::option::Option::None,
                };
                ::dinoco::MutationExecutor::insert(client, query).await?;
            }
        }
    });

    let has_nested_insert = !insert_nested_relations.is_empty() || !many_to_many_keys.is_empty();
    let nested_value_checks = insert_nested_relations
        .iter()
        .map(|field| {
            let ident = &field.ident;
            if vec_inner(&field.ty).is_some() {
                quote! { !self.#ident.is_empty() }
            } else {
                quote! { self.#ident.is_some() }
            }
        })
        .chain(many_to_many_keys.iter().map(|field| {
            let ident = &field.ident;
            quote! { self.#ident.is_some() }
        }));

    let mut belongs_to_groups = Vec::<(&Type, Vec<(&ParsedField, &ParsedField)>)>::new();
    for field in &relations {
        if field.kind != FieldKind::BelongsTo {
            continue;
        }

        let Some(target) = field.target_ty.as_ref() else {
            continue;
        };
        let inferred_foreign_key;
        let foreign_key = if let Some(foreign_key) = field.foreign_key.as_deref() {
            foreign_key
        } else {
            let Some(inferred) = infer_belongs_to_foreign_key(&field.name, &scalar_fields) else {
                continue;
            };
            inferred_foreign_key = inferred;
            inferred_foreign_key.as_str()
        };
        let Some(foreign_key_field) = scalar_fields.iter().find(|scalar| scalar.name == foreign_key) else {
            continue;
        };

        let key = type_key(target);
        if let Some((_, bindings)) = belongs_to_groups.iter_mut().find(|(candidate, _)| type_key(candidate) == key) {
            bindings.push((field, foreign_key_field));
        } else {
            belongs_to_groups.push((target, vec![(field, foreign_key_field)]));
        }
    }

    let belongs_to_binders = belongs_to_groups.iter().map(|(target, bindings)| {
        let (default_relation, default_foreign_key) = bindings.first().expect("belongs-to binding");
        let default_foreign_key_ident = &default_foreign_key.ident;
        let default_references = default_relation.references.as_deref().unwrap_or("id");
        let default_references_ident = format_ident!("{}", default_references);
        let default_assignment = if default_foreign_key.is_option {
            quote! {
                self.#default_foreign_key_ident =
                    ::core::option::Option::Some(parent.#default_references_ident.clone());
            }
        } else {
            quote! { self.#default_foreign_key_ident = parent.#default_references_ident.clone(); }
        };

        let relation_arms = bindings.iter().map(|(field, foreign_key_field)| {
            let foreign_key = &foreign_key_field.name;
            let foreign_key_ident = &foreign_key_field.ident;
            let references = field.references.as_deref().unwrap_or("id");
            let references_ident = format_ident!("{}", references);
            let assignment = if foreign_key_field.is_option {
                quote! {
                    self.#foreign_key_ident = ::core::option::Option::Some(parent.#references_ident.clone());
                }
            } else {
                quote! { self.#foreign_key_ident = parent.#references_ident.clone(); }
            };

            if let Some(relation_name) = field.relation_name.as_deref().filter(|name| *name != foreign_key) {
                quote! { #relation_name | #foreign_key => { #assignment } }
            } else {
                quote! { #foreign_key => { #assignment } }
            }
        });

        quote! {
            impl ::dinoco::DinocoBelongsTo<#target> for #name {
                fn dinoco_bind_parent(&mut self, parent: &#target) {
                    #default_assignment
                }

                fn dinoco_bind_parent_relation(&mut self, relation: &'static str, parent: &#target) {
                    match relation {
                        #(#relation_arms)*
                        _ => self.dinoco_bind_parent(parent),
                    }
                }
            }
        }
    });

    Ok(quote! {
        pub struct #where_name {
            #(#where_fields,)*
            #(#many_to_many_where_fields,)*
            #(#relation_where_fields,)*
        }

        impl ::core::default::Default for #where_name {
            fn default() -> Self {
                Self {
                    #(#where_defaults,)*
                    #(#many_to_many_where_defaults,)*
                    #(#relation_where_defaults,)*
                }
            }
        }

        pub struct #order_by_name {
            #(#order_by_fields,)*
        }

        impl ::core::default::Default for #order_by_name {
            fn default() -> Self {
                Self {
                    #(#order_by_defaults,)*
                }
            }
        }

        pub struct #update_name {
            #(#update_fields,)*
            #(#many_to_many_update_fields,)*
        }

        impl ::core::default::Default for #update_name {
            fn default() -> Self {
                Self {
                    #(#update_defaults,)*
                    #(#many_to_many_update_defaults,)*
                }
            }
        }

        #[derive(Debug)]
        pub struct #count_name {
            pub total: i64,
            #(#count_relation_fields,)*
        }

        impl ::core::default::Default for #count_name {
            fn default() -> Self {
                Self {
                    total: 0,
                    #(#count_relation_defaults,)*
                }
            }
        }

        #[derive(Default)]
        pub struct #count_include_name {}

        impl #count_include_name {
            #(#count_methods)*
        }

        impl ::core::default::Default for #name {
            fn default() -> Self {
                Self {
                    #(#default_scalar_initializers,)*
                    #(#relation_initializers,)*
                    #(#many_to_many_key_initializers,)*
                }
            }
        }

        impl #name {
            #[allow(clippy::too_many_arguments)]
            pub fn new(#(#new_params),*) -> Self {
                Self {
                    #(#new_scalar_initializers,)*
                    #(#relation_initializers,)*
                    #(#many_to_many_key_initializers,)*
                }
            }
        }

        #[derive(Default)]
        pub struct #include_name {}

        impl #include_name {
            #(#include_methods)*
        }

        #[::dinoco::async_trait]
        impl ::dinoco::DinocoEntity for #name {
            const TABLE_NAME: &'static str = #table_name;
            const DATABASES: &'static [&'static str] = &[#(#databases),*];
            const FIELDS: &'static [&'static str] = &[#(#field_names),*];
            const UPDATED_AT_FIELDS: &'static [::dinoco::UpdatedAtField] = &[#(#updated_at_fields),*];

            type Where = #where_name;
            type OrderBy = #order_by_name;
            type Include = #include_name;
            type Update = #update_name;
            type Count = #count_name;
            type CountInclude = #count_include_name;
        }

        impl ::dinoco::DinocoProjection<#name> for #name {
            const FIELDS: &'static [&'static str] = <#name as ::dinoco::DinocoEntity>::FIELDS;
        }

        impl ::dinoco::DinocoRowOf for #name {
            type Model = #name;
        }

        ::dinoco::__dinoco_sqlite! {
            impl ::dinoco::DinocoSqlite for #name {
                fn from_sqlite_row(row: &::dinoco::SqliteRow<'_>) -> ::core::option::Option<Self> {
                    ::core::option::Option::Some(Self {
                        #(#row_initializers,)*
                        #(#relation_initializers,)*
                        #(#many_to_many_key_initializers,)*
                    })
                }
            }
        }

        ::dinoco::__dinoco_postgres! {
            impl ::dinoco::DinocoPostgres for #name {
                fn from_deadpool_posgres_row(row: &::dinoco::DeadpoolPostgresRow) -> ::core::option::Option<Self> {
                    <Self as ::dinoco::DinocoPostgres>::from_postgres_row(row)
                }

                fn from_deadpool_postgres_row(row: &::dinoco::DeadpoolPostgresRow) -> ::core::option::Option<Self> {
                    <Self as ::dinoco::DinocoPostgres>::from_postgres_row(row)
                }

                fn from_postgres_row(row: &::dinoco::PostgresRow) -> ::core::option::Option<Self> {
                    ::core::option::Option::Some(Self {
                        #(#postgres_row_initializers,)*
                        #(#relation_initializers,)*
                        #(#many_to_many_key_initializers,)*
                    })
                }
            }
        }

        ::dinoco::__dinoco_mysql! {
            impl ::dinoco::DinocoMysql for #name {
                fn from_mysql_row(row: &::dinoco::MysqlRow) -> ::core::option::Option<Self> {
                    <Self as ::dinoco::DinocoMysql>::from_mysql_row_owned(::core::clone::Clone::clone(row))
                }

                fn from_mysql_row_owned(mut row: ::dinoco::MysqlRow) -> ::core::option::Option<Self> {
                    ::core::option::Option::Some(Self {
                        #(#mysql_row_initializers,)*
                        #(#relation_initializers,)*
                        #(#many_to_many_key_initializers,)*
                    })
                }
            }
        }

        impl ::dinoco::DinocoRelationValue for #name {
            fn dinoco_relation_value(&self, field: &'static str) -> ::core::option::Option<::dinoco::DinocoValue> {
                match field {
                    #(#relation_value_arms)*
                    _ => ::core::option::Option::None,
                }
            }
        }

        impl ::dinoco::DinocoFieldSlot for #name {
            fn dinoco_field_slot(&mut self, field: &str) -> ::core::option::Option<&mut dyn ::core::any::Any> {
                match field {
                    #(#field_slot_arms)*
                    _ => ::core::option::Option::None,
                }
            }
        }

        impl ::dinoco::DinocoInsertable for #name {
            const INSERT_FIELDS: &'static [&'static str] = &[#(#insert_field_names),*];

            fn dinoco_insert_values(&self) -> ::std::vec::Vec<::dinoco::DinocoValue> {
                ::std::vec![#(#insert_values),*]
            }

            fn dinoco_insert_identity(&self) -> ::std::vec::Vec<::dinoco::FindWhere> {
                ::std::vec![#(#insert_identity_conditions),*]
            }

            fn dinoco_into_insert_values(mut self) -> ::std::vec::Vec<::dinoco::DinocoValue> {
                ::std::vec![#(#into_insert_values),*]
            }
        }

        impl ::dinoco::InsertPayload<#name> for #name {
            const HAS_NESTED: bool = #has_nested_insert;

            fn dinoco_insert_model(&self) -> #name {
                #name {
                    #(#insert_model_scalar_initializers,)*
                    #(#relation_initializers,)*
                    #(#many_to_many_key_initializers,)*
                }
            }

            fn dinoco_into_insert_model(mut self) -> #name {
                #(#into_insert_model_steps)*
                #(#reset_relations)*
                #(#reset_many_to_many_keys)*
                self
            }

            fn dinoco_has_nested_values(&self) -> bool {
                false #(|| #nested_value_checks)*
            }

            fn dinoco_insert_nested<'a, C>(
                &'a self,
                parent: &'a #name,
                client: &'a C,
            ) -> ::dinoco::InsertNestedFuture<'a>
            where
                C: ::dinoco::MutationExecutor + 'a,
            {
                ::std::boxed::Box::pin(async move {
                    #(#insert_nested_steps)*
                    #(#many_to_many_insert_steps)*

                    Ok(())
                })
            }

        }

        impl ::dinoco::DinocoCountModel<#name> for #count_name {
            fn dinoco_set_total(&mut self, total: i64) {
                self.total = total;
            }
        }

        #(#relation_apply_impls)*
        #(#belongs_to_binders)*
        #count_apply_impl
        #watch_impl
    })
}

fn expand_entity_extend(input: DeriveInput) -> syn::Result<proc_macro2::TokenStream> {
    let name = input.ident;
    let model = parse_extend_model(&input.attrs)?;

    let Data::Struct(data) = input.data else {
        return Err(syn::Error::new_spanned(name, "EntityExtend can only be derived for structs"));
    };

    let Fields::Named(fields) = data.fields else {
        return Err(syn::Error::new_spanned(name, "EntityExtend only supports structs with named fields"));
    };

    let mut scalar_fields = Vec::new();
    let mut relations = Vec::new();

    for field in fields.named.iter() {
        let parsed = ParsedExtendField::new(field)?;

        match parsed.kind {
            FieldKind::Scalar => scalar_fields.push(parsed),
            FieldKind::HasMany | FieldKind::BelongsTo | FieldKind::HasOne => relations.push(parsed),
            FieldKind::ManyToManyKey | FieldKind::Extra => {}
        }
    }

    let scalar_validations = scalar_fields.iter().map(|field| {
        let ident = &field.ident;
        let ty = &field.ty;

        quote! {
            let _ = |model: &#model| {
                let _: &#ty = &model.#ident;
            };
        }
    });

    let relation_validations = relations.iter().map(|field| {
        let ident = &field.ident;

        quote! {
            let _ = |include: &<#model as ::dinoco::DinocoEntity>::Include| {
                let _ = include.#ident();
            };
        }
    });

    let field_names = scalar_fields.iter().map(|field| {
        let name = &field.name;
        quote! { #name }
    });

    let mut scalar_index = 0usize;
    let row_initializers = scalar_fields
        .iter()
        .map(|field| {
            let ident = &field.ident;
            let index = scalar_index;
            scalar_index += 1;

            quote! { #ident: row.get(#index).ok()? }
        })
        .collect::<Vec<_>>();

    let mut scalar_index = 0usize;
    let postgres_row_initializers = scalar_fields
        .iter()
        .map(|field| {
            let ident = &field.ident;
            let index = scalar_index;
            scalar_index += 1;
            let value = postgres_row_value(&field.ty, field.is_option, quote! { #index });

            quote! { #ident: #value }
        })
        .collect::<Vec<_>>();

    let mut scalar_index = 0usize;
    let mysql_row_initializers = scalar_fields
        .iter()
        .map(|field| {
            let ident = &field.ident;
            let index = scalar_index;
            scalar_index += 1;
            let value = mysql_row_value(&field.ty, field.is_option, quote! { #index });
            quote! { #ident: #value }
        })
        .collect::<Vec<_>>();

    let relation_initializers = relations
        .iter()
        .map(|field| {
            let ident = &field.ident;
            quote! { #ident: ::core::default::Default::default() }
        })
        .collect::<Vec<_>>();

    let field_slot_arms = scalar_fields.iter().map(|field| {
        let ident = &field.ident;
        let name = &field.name;
        quote! { #name => ::core::option::Option::Some(&mut self.#ident as &mut dyn ::core::any::Any), }
    });

    let relation_value_arms = scalar_fields.iter().map(|field| {
        let ident = &field.ident;
        let name = &field.name;

        if field.is_option {
            quote! { #name => self.#ident.as_ref().map(::core::convert::Into::into), }
        } else {
            quote! { #name => ::core::option::Option::Some((&self.#ident).into()), }
        }
    });

    let mut relation_groups = Vec::<(&Type, Vec<&ParsedExtendField>)>::new();
    for field in &relations {
        let target = field.target_ty.as_ref().expect("relation target");
        let key = type_key(target);
        if let Some((_, fields)) = relation_groups.iter_mut().find(|(candidate, _)| type_key(candidate) == key) {
            fields.push(field);
        } else {
            relation_groups.push((target, vec![field]));
        }
    }

    let relation_apply_impls = relation_groups.iter().map(|(target, fields)| {
        let many_arms = fields.iter().filter(|field| field.kind == FieldKind::HasMany).map(|field| {
            let relation_name = &field.name;
            let ident = &field.ident;
            quote! { #relation_name => self.#ident = values, }
        });
        let one_arms =
            fields.iter().filter(|field| matches!(field.kind, FieldKind::BelongsTo | FieldKind::HasOne)).map(|field| {
                let relation_name = &field.name;
                let ident = &field.ident;
                if field.boxed_relation {
                    quote! { #relation_name => self.#ident = value.map(::std::boxed::Box::new), }
                } else {
                    quote! { #relation_name => self.#ident = value, }
                }
            });

        quote! {
            impl ::dinoco::DinocoRelationApply<#target> for #name {
                fn dinoco_apply_many(&mut self, relation: &'static str, values: ::std::vec::Vec<#target>) {
                    match relation {
                        #(#many_arms)*
                        _ => {}
                    }
                }

                fn dinoco_apply_one(&mut self, relation: &'static str, value: ::core::option::Option<#target>) {
                    match relation {
                        #(#one_arms)*
                        _ => {}
                    }
                }
            }
        }
    });

    let insert_model_assignments = scalar_fields.iter().map(|field| {
        let ident = &field.ident;
        quote! { model.#ident = self.#ident.clone(); }
    });

    let insert_nested_steps = relations.iter().filter(|field| field.kind == FieldKind::HasMany).filter_map(|field| {
        let ident = &field.ident;
        let ty = &field.ty;

        // A related row may be a model or a projection of one: either way it
        // is inserted as the model it reads.
        if let Some(inner) = vec_inner(ty) {
            Some(quote! {
                let mut nested_items = ::std::vec::Vec::new();

                for value in &self.#ident {
                    let mut item = <#inner as ::dinoco::InsertPayload<
                        <#inner as ::dinoco::DinocoRowOf>::Model,
                    >>::dinoco_insert_model(value);
                    <<#inner as ::dinoco::DinocoRowOf>::Model as ::dinoco::DinocoBelongsTo<#model>>::dinoco_bind_parent(
                        &mut item,
                        parent,
                    );
                    nested_items.push(item);
                }

                if !nested_items.is_empty() {
                    ::dinoco::execute_insert_payloads::<
                        <#inner as ::dinoco::DinocoRowOf>::Model,
                        <#inner as ::dinoco::DinocoRowOf>::Model,
                        <#inner as ::dinoco::DinocoRowOf>::Model,
                        C,
                    >(&nested_items, client)
                    .await?;
                }
            })
        } else {
            let inner = field.target_ty.as_ref()?;

            Some(quote! {
                if let ::core::option::Option::Some(value) = &self.#ident {
                    let mut item = <#inner as ::dinoco::InsertPayload<
                        <#inner as ::dinoco::DinocoRowOf>::Model,
                    >>::dinoco_insert_model(value);
                    <<#inner as ::dinoco::DinocoRowOf>::Model as ::dinoco::DinocoBelongsTo<#model>>::dinoco_bind_parent(
                        &mut item,
                        parent,
                    );
                    ::dinoco::execute_insert_payloads::<
                        <#inner as ::dinoco::DinocoRowOf>::Model,
                        <#inner as ::dinoco::DinocoRowOf>::Model,
                        <#inner as ::dinoco::DinocoRowOf>::Model,
                        C,
                    >(&[item], client)
                    .await?;
                }
            })
        }
    });

    let has_nested_insert = relations.iter().any(|field| field.kind == FieldKind::HasMany);
    let nested_value_checks = relations.iter().filter(|field| field.kind == FieldKind::HasMany).map(|field| {
        let ident = &field.ident;
        if vec_inner(&field.ty).is_some() {
            quote! { !self.#ident.is_empty() }
        } else {
            quote! { self.#ident.is_some() }
        }
    });

    let insert_payload_impl = quote! {
        impl ::dinoco::InsertPayload<#model> for #name {
            const HAS_NESTED: bool = #has_nested_insert;

            fn dinoco_insert_model(&self) -> #model {
                let mut model = <#model as ::core::default::Default>::default();
                #(#insert_model_assignments)*
                model
            }

            fn dinoco_has_nested_values(&self) -> bool {
                false #(|| #nested_value_checks)*
            }

            fn dinoco_insert_nested<'a, C>(
                &'a self,
                parent: &'a #model,
                client: &'a C,
            ) -> ::dinoco::InsertNestedFuture<'a>
            where
                C: ::dinoco::MutationExecutor + 'a,
            {
                ::std::boxed::Box::pin(async move {
                    #(#insert_nested_steps)*

                    Ok(())
                })
            }
        }
    };

    Ok(quote! {
        #[doc(hidden)]
        const _: () = {
            #(#scalar_validations)*
            #(#relation_validations)*
        };

        impl ::dinoco::DinocoProjection<#model> for #name {
            const FIELDS: &'static [&'static str] = &[#(#field_names),*];
        }

        impl ::dinoco::DinocoRowOf for #name {
            type Model = #model;
        }

        ::dinoco::__dinoco_sqlite! {
            impl ::dinoco::DinocoSqlite for #name {
                fn from_sqlite_row(row: &::dinoco::SqliteRow<'_>) -> ::core::option::Option<Self> {
                    ::core::option::Option::Some(Self {
                        #(#row_initializers,)*
                        #(#relation_initializers,)*
                    })
                }
            }
        }

        ::dinoco::__dinoco_postgres! {
            impl ::dinoco::DinocoPostgres for #name {
                fn from_deadpool_posgres_row(row: &::dinoco::DeadpoolPostgresRow) -> ::core::option::Option<Self> {
                    <Self as ::dinoco::DinocoPostgres>::from_postgres_row(row)
                }

                fn from_deadpool_postgres_row(row: &::dinoco::DeadpoolPostgresRow) -> ::core::option::Option<Self> {
                    <Self as ::dinoco::DinocoPostgres>::from_postgres_row(row)
                }

                fn from_postgres_row(row: &::dinoco::PostgresRow) -> ::core::option::Option<Self> {
                    ::core::option::Option::Some(Self {
                        #(#postgres_row_initializers,)*
                        #(#relation_initializers,)*
                    })
                }
            }
        }

        ::dinoco::__dinoco_mysql! {
            impl ::dinoco::DinocoMysql for #name {
                fn from_mysql_row(row: &::dinoco::MysqlRow) -> ::core::option::Option<Self> {
                    <Self as ::dinoco::DinocoMysql>::from_mysql_row_owned(::core::clone::Clone::clone(row))
                }

                fn from_mysql_row_owned(mut row: ::dinoco::MysqlRow) -> ::core::option::Option<Self> {
                    ::core::option::Option::Some(Self {
                        #(#mysql_row_initializers,)*
                        #(#relation_initializers,)*
                    })
                }
            }
        }

        impl ::dinoco::DinocoRelationValue for #name {
            fn dinoco_relation_value(&self, field: &'static str) -> ::core::option::Option<::dinoco::DinocoValue> {
                match field {
                    #(#relation_value_arms)*
                    _ => ::core::option::Option::None,
                }
            }
        }

        impl ::dinoco::DinocoFieldSlot for #name {
            fn dinoco_field_slot(&mut self, field: &str) -> ::core::option::Option<&mut dyn ::core::any::Any> {
                match field {
                    #(#field_slot_arms)*
                    _ => ::core::option::Option::None,
                }
            }
        }

        #(#relation_apply_impls)*
        #insert_payload_impl
    })
}

fn group_relations_by_target(relations: &[ParsedField]) -> Vec<(&Type, Vec<&ParsedField>)> {
    let mut groups = Vec::<(&Type, Vec<&ParsedField>)>::new();

    for field in relations {
        let target = field.target_ty.as_ref().expect("relation target");
        let key = type_key(target);
        if let Some((_, fields)) = groups.iter_mut().find(|(candidate, _)| type_key(candidate) == key) {
            fields.push(field);
        } else {
            groups.push((target, vec![field]));
        }
    }

    groups
}

fn type_key(ty: &Type) -> String {
    quote! { #ty }.to_string()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FieldKind {
    Scalar,
    HasMany,
    /// Singular relation whose foreign key is a local field.
    BelongsTo,
    /// Non-owning side of a one-to-one: the foreign key lives on the target.
    HasOne,
    ManyToManyKey,
    Extra,
}

struct ParsedField {
    ident: syn::Ident,
    name: String,
    ty: Type,
    kind: FieldKind,
    target_ty: Option<Type>,
    boxed_relation: bool,
    foreign_key: Option<String>,
    references: Option<String>,
    relation_name: Option<String>,
    is_option: bool,
    primary_key: bool,
    fulltext: Vec<String>,
    default_value: Option<DefaultValue>,
    auto_generate: Option<AutoGenerate>,
    updated_at: bool,
    many_to_many: bool,
    join_table: Option<String>,
    parent_field: Option<String>,
    join_parent_field: Option<String>,
    join_child_field: Option<String>,
}

enum DefaultValue {
    Expr(syn::Expr),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AutoGenerate {
    Uuid,
    Snowflake,
    Autoincrement,
}

impl ParsedField {
    fn is_required_new_param(&self) -> bool {
        self.kind == FieldKind::Scalar
            && !self.is_option
            && self.default_value.is_none()
            && self.auto_generate.is_none()
    }

    fn new(field: &Field, parent_snake: &str) -> syn::Result<Self> {
        let ident = field.ident.clone().ok_or_else(|| syn::Error::new_spanned(field, "field must have a name"))?;
        let name = ident.to_string();
        let mut extra = false;
        let mut enum_field = false;
        let mut relation_kind = None;
        let mut one_to_one = false;
        let mut inverse = false;
        let mut foreign_key = None;
        let mut references = None;
        let mut relation_name = None;
        let mut primary_key = false;
        let mut fulltext = Vec::new();
        let mut default_value = None;
        let mut auto_generate = None;
        let mut updated_at = false;
        let mut many_to_many = false;
        let mut join_table = None;
        let mut parent_field = None;
        let mut join_parent_field = None;
        let mut join_child_field = None;

        for attr in &field.attrs {
            if !attr.path().is_ident("dinoco") {
                continue;
            }

            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("extra") {
                    extra = true;
                    return Ok(());
                }

                // `scalar` (written by `set_runtime_struct`) and `enum` both mark
                // a column whose type the derive can't tell from a relation.
                if meta.path.is_ident("enum") || meta.path.is_ident("scalar") {
                    enum_field = true;
                    return Ok(());
                }

                if meta.path.is_ident("one_to_many") {
                    relation_kind = Some(FieldKind::HasMany);
                    return Ok(());
                }

                if meta.path.is_ident("many_to_many") {
                    relation_kind = Some(FieldKind::HasMany);
                    many_to_many = true;
                    return Ok(());
                }

                if meta.path.is_ident("many_to_many_key") {
                    relation_kind = Some(FieldKind::ManyToManyKey);
                    many_to_many = true;
                    return Ok(());
                }

                if meta.path.is_ident("many_to_one") || meta.path.is_ident("one_to_one") {
                    relation_kind = Some(FieldKind::BelongsTo);
                    one_to_one = meta.path.is_ident("one_to_one");
                    return Ok(());
                }

                if meta.path.is_ident("inverse") {
                    inverse = true;
                    return Ok(());
                }

                if meta.path.is_ident("foreign_key") {
                    let value = meta.value()?.parse::<LitStr>()?;
                    foreign_key = Some(value.value());
                    return Ok(());
                }

                if meta.path.is_ident("references") {
                    let value = meta.value()?.parse::<LitStr>()?;
                    references = Some(value.value());
                    return Ok(());
                }

                if meta.path.is_ident("relation_name") {
                    relation_name = Some(meta.value()?.parse::<LitStr>()?.value());
                    return Ok(());
                }

                if meta.path.is_ident("join_table") {
                    join_table = Some(meta.value()?.parse::<LitStr>()?.value());
                    return Ok(());
                }

                if meta.path.is_ident("parent_field") {
                    parent_field = Some(meta.value()?.parse::<LitStr>()?.value());
                    return Ok(());
                }

                if meta.path.is_ident("join_parent_field") {
                    join_parent_field = Some(meta.value()?.parse::<LitStr>()?.value());
                    return Ok(());
                }

                if meta.path.is_ident("join_child_field") {
                    join_child_field = Some(meta.value()?.parse::<LitStr>()?.value());
                    return Ok(());
                }

                if meta.path.is_ident("primary_key") {
                    primary_key = true;
                    return Ok(());
                }

                if meta.path.is_ident("updated_at") {
                    updated_at = true;
                    return Ok(());
                }

                if meta.path.is_ident("fulltext") {
                    if meta.input.peek(syn::Token![=]) {
                        let value = meta.value()?.parse::<LitStr>()?;
                        fulltext = value
                            .value()
                            .split(',')
                            .map(str::trim)
                            .filter(|field| !field.is_empty())
                            .map(ToString::to_string)
                            .collect();
                        if fulltext.is_empty() {
                            return Err(meta.error("fulltext requires at least one field"));
                        }
                    } else {
                        fulltext = vec![name.clone()];
                    }
                    return Ok(());
                }

                if meta.path.is_ident("default") {
                    let value = meta.value()?.parse::<syn::Expr>()?;
                    default_value = Some(DefaultValue::Expr(value));
                    return Ok(());
                }

                if meta.path.is_ident("auto_generate") {
                    let value = meta.value()?.parse::<syn::Path>()?;
                    let Some(segment) = value.segments.last() else {
                        return Err(meta.error("auto_generate requires uuid, snowflake, or autoincrement"));
                    };

                    auto_generate = Some(match segment.ident.to_string().as_str() {
                        "uuid" => AutoGenerate::Uuid,
                        "snowflake" => AutoGenerate::Snowflake,
                        "autoincrement" => AutoGenerate::Autoincrement,
                        _ => return Err(meta.error("auto_generate supports uuid, snowflake, or autoincrement")),
                    });
                    return Ok(());
                }

                Err(meta.error("unknown dinoco field attribute"))
            })?;
        }

        if inverse {
            if !one_to_one {
                return Err(syn::Error::new_spanned(field, "#[dinoco(inverse)] is only valid on one_to_one relations"));
            }
            relation_kind = Some(FieldKind::HasOne);
        }

        if extra {
            return Ok(Self {
                ident,
                name,
                ty: field.ty.clone(),
                kind: FieldKind::Extra,
                target_ty: None,
                boxed_relation: false,
                foreign_key,
                references,
                relation_name,
                is_option: false,
                primary_key,
                fulltext,
                default_value,
                auto_generate,
                updated_at,
                many_to_many,
                join_table,
                parent_field,
                join_parent_field,
                join_child_field,
            });
        }

        if relation_kind == Some(FieldKind::ManyToManyKey) {
            if option_inner(&field.ty).is_none() {
                return Err(syn::Error::new_spanned(field, "many-to-many virtual keys must be optional"));
            }
            if join_table.is_none()
                || parent_field.is_none()
                || join_parent_field.is_none()
                || join_child_field.is_none()
            {
                return Err(syn::Error::new_spanned(
                    field,
                    "many-to-many virtual keys require join_table, parent_field, join_parent_field, and join_child_field",
                ));
            }

            return Ok(Self {
                ident,
                name,
                ty: field.ty.clone(),
                kind: FieldKind::ManyToManyKey,
                target_ty: None,
                boxed_relation: false,
                foreign_key,
                references,
                relation_name,
                is_option: true,
                primary_key,
                fulltext,
                default_value,
                auto_generate,
                updated_at,
                many_to_many,
                join_table,
                parent_field,
                join_parent_field,
                join_child_field,
            });
        }

        if let Some(inner) = vec_inner(&field.ty)
            && !is_u8(inner)
        {
            if relation_kind.is_none() {
                return Err(syn::Error::new_spanned(
                    field,
                    "relation fields require an explicit #[dinoco(...)] relation attribute",
                ));
            }

            return Ok(Self {
                ident,
                name,
                ty: field.ty.clone(),
                kind: FieldKind::HasMany,
                target_ty: Some(inner.clone()),
                boxed_relation: false,
                foreign_key,
                references,
                relation_name,
                is_option: false,
                primary_key,
                fulltext,
                default_value,
                auto_generate,
                updated_at,
                many_to_many,
                join_table,
                parent_field,
                join_parent_field,
                join_child_field,
            });
        }

        if let Some(inner) = option_inner(&field.ty)
            && let target = box_inner(inner).unwrap_or(inner)
            && is_custom_type(target)
            && !enum_field
        {
            if relation_kind.is_none() {
                return Err(syn::Error::new_spanned(
                    field,
                    "relation fields require an explicit #[dinoco(...)] relation attribute",
                ));
            }

            return Ok(Self {
                ident,
                name,
                ty: field.ty.clone(),
                kind: if relation_kind == Some(FieldKind::HasOne) { FieldKind::HasOne } else { FieldKind::BelongsTo },
                target_ty: Some(target.clone()),
                boxed_relation: box_inner(inner).is_some(),
                foreign_key,
                references,
                relation_name,
                is_option: true,
                primary_key,
                fulltext,
                default_value,
                auto_generate,
                updated_at,
                many_to_many,
                join_table,
                parent_field,
                join_parent_field,
                join_child_field,
            });
        }

        Ok(Self {
            ident,
            name,
            ty: field.ty.clone(),
            kind: FieldKind::Scalar,
            target_ty: None,
            boxed_relation: false,
            foreign_key: if foreign_key.is_none() && relation_kind == Some(FieldKind::HasMany) {
                Some(format!("{parent_snake}_id"))
            } else {
                foreign_key
            },
            references,
            relation_name,
            is_option: option_inner(&field.ty).is_some(),
            primary_key,
            fulltext,
            default_value,
            auto_generate,
            updated_at,
            many_to_many,
            join_table,
            parent_field,
            join_parent_field,
            join_child_field,
        })
    }
}

struct ParsedExtendField {
    ident: syn::Ident,
    name: String,
    ty: Type,
    kind: FieldKind,
    target_ty: Option<Type>,
    boxed_relation: bool,
    is_option: bool,
}

impl ParsedExtendField {
    fn new(field: &Field) -> syn::Result<Self> {
        let ident = field.ident.clone().ok_or_else(|| syn::Error::new_spanned(field, "field must have a name"))?;
        let name = ident.to_string();

        if let Some(inner) = vec_inner(&field.ty)
            && !is_u8(inner)
        {
            return Ok(Self {
                ident,
                name,
                ty: field.ty.clone(),
                kind: FieldKind::HasMany,
                target_ty: Some(inner.clone()),
                boxed_relation: false,
                is_option: false,
            });
        }

        if let Some(inner) = option_inner(&field.ty)
            && let target = box_inner(inner).unwrap_or(inner)
            && is_custom_type(target)
        {
            return Ok(Self {
                ident,
                name,
                ty: field.ty.clone(),
                kind: FieldKind::BelongsTo,
                target_ty: Some(target.clone()),
                boxed_relation: box_inner(inner).is_some(),
                is_option: true,
            });
        }

        Ok(Self {
            ident,
            name,
            ty: field.ty.clone(),
            kind: FieldKind::Scalar,
            target_ty: None,
            boxed_relation: false,
            is_option: option_inner(&field.ty).is_some(),
        })
    }
}

/// The `#[dinoco(...)]` attributes of an `Entity` struct.
#[derive(Default)]
struct EntityAttributes {
    table_name: Option<String>,
    /// `#[dinoco(database = "Main")]`, once per database the model lives
    /// in, in the order its reads try them.
    databases: Vec<String>,
    /// `#[dinoco(watch_changes)]`, written for `@@with_watch_changes`: the
    /// model implements `DinocoWatch`.
    watch_changes: bool,
}

fn parse_entity_attributes(attrs: &[syn::Attribute]) -> syn::Result<EntityAttributes> {
    let mut attributes = EntityAttributes::default();

    for attr in attrs {
        if !attr.path().is_ident("dinoco") {
            continue;
        }

        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("table_name") {
                let value = meta.value()?.parse::<LitStr>()?;
                attributes.table_name = Some(value.value());
                return Ok(());
            }
            if meta.path.is_ident("watch_changes") {
                attributes.watch_changes = true;
                return Ok(());
            }
            if meta.path.is_ident("database") {
                let value = meta.value()?.parse::<LitStr>()?;
                attributes.databases.push(value.value());
                return Ok(());
            }

            Err(meta.error("unknown dinoco entity attribute"))
        })?;
    }

    Ok(attributes)
}

fn parse_extend_model(attrs: &[syn::Attribute]) -> syn::Result<syn::Path> {
    for attr in attrs {
        if attr.path().is_ident("extend") {
            return attr.parse_args::<syn::Path>();
        }
    }

    Err(syn::Error::new(proc_macro2::Span::call_site(), "missing #[extend(ModelName)] attribute"))
}

fn infer_belongs_to_foreign_key(relation_name: &str, scalar_fields: &[ParsedField]) -> Option<String> {
    let pascal = relation_name
        .split('_')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            let Some(first) = chars.next() else {
                return String::new();
            };

            first.to_uppercase().chain(chars).collect::<String>()
        })
        .collect::<String>();

    let candidates = [
        format!("{relation_name}Id"),
        format!("{relation_name}_id"),
        format!("{relation_name}ID"),
        format!("{relation_name}{pascal}Id"),
    ];

    candidates.into_iter().find(|candidate| scalar_fields.iter().any(|field| field.name == *candidate))
}

/// The columns a relation is matched on: `(parent_field, child_field)`, where
/// `parent_field` is on this entity's table and `child_field` on the related
/// table. Includes, relation counts and relation filters all use these keys.
fn relation_keys(field: &ParsedField, scalar_fields: &[ParsedField], parent_snake: &str) -> (String, String) {
    let references = field.references.clone().unwrap_or_else(|| "id".to_string());

    match field.kind {
        FieldKind::BelongsTo => {
            let foreign_key = field
                .foreign_key
                .clone()
                .or_else(|| infer_belongs_to_foreign_key(&field.name, scalar_fields))
                .unwrap_or_else(|| format!("{}_id", field.name));
            (foreign_key, references)
        }
        // The foreign key lives on the target (or the join table), so the
        // lookup runs the other way around: local `references` -> target key.
        _ => {
            let child_field = field.foreign_key.clone().unwrap_or_else(|| format!("{parent_snake}_id"));
            (references, child_field)
        }
    }
}

/// `(join_table, join_parent_field, join_child_field)` of a many-to-many
/// relation field.
fn many_to_many_join(field: &ParsedField) -> Option<(&str, &str, &str)> {
    if !field.many_to_many || field.kind != FieldKind::HasMany {
        return None;
    }

    let join_table = field.join_table.as_deref()?;
    let join_parent_field = field.join_parent_field.as_deref().expect("many-to-many parent join field");
    let join_child_field = field.join_child_field.as_deref().expect("many-to-many child join field");
    Some((join_table, join_parent_field, join_child_field))
}

fn should_insert_nested_relation(field: &ParsedField, scalar_fields: &[ParsedField]) -> bool {
    if field.many_to_many {
        return false;
    }

    match field.kind {
        FieldKind::HasMany | FieldKind::HasOne => true,
        FieldKind::BelongsTo => {
            let Some(foreign_key) = field.foreign_key.as_deref() else {
                return true;
            };

            !scalar_fields.iter().any(|scalar| scalar.name == foreign_key)
        }
        FieldKind::Scalar | FieldKind::ManyToManyKey | FieldKind::Extra => false,
    }
}

fn default_field_value(field: &ParsedField) -> proc_macro2::TokenStream {
    if let Some(DefaultValue::Expr(value)) = &field.default_value {
        return quote! { #value };
    }

    match field.auto_generate {
        Some(AutoGenerate::Uuid) => quote! { ::dinoco::new_uuid() },
        Some(AutoGenerate::Snowflake) => quote! { ::dinoco::new_snowflake_id() },
        Some(AutoGenerate::Autoincrement) | None if field.is_option => quote! { ::core::option::Option::None },
        Some(AutoGenerate::Autoincrement) | None => quote! { ::core::default::Default::default() },
    }
}

fn insert_model_field_value(field: &ParsedField) -> proc_macro2::TokenStream {
    let ident = &field.ident;

    match field.auto_generate {
        Some(AutoGenerate::Uuid) if is_string(&field.ty) => {
            quote! {
                if self.#ident.is_empty() {
                    ::dinoco::new_uuid()
                } else {
                    self.#ident.clone()
                }
            }
        }
        Some(AutoGenerate::Snowflake) => {
            let ty = &field.ty;
            quote! {
                if self.#ident == <#ty as ::core::default::Default>::default() {
                    ::dinoco::new_snowflake_id()
                } else {
                    self.#ident.clone()
                }
            }
        }
        Some(AutoGenerate::Uuid) => default_field_value(field),
        Some(AutoGenerate::Autoincrement) | None => quote! { self.#ident.clone() },
    }
}

fn vec_inner(ty: &Type) -> Option<&Type> {
    let Type::Path(type_path) = ty else {
        return None;
    };

    let segment = type_path.path.segments.last()?;

    if segment.ident != "Vec" {
        return None;
    }

    let PathArguments::AngleBracketed(args) = &segment.arguments else {
        return None;
    };

    let GenericArgument::Type(inner) = args.args.first()? else {
        return None;
    };

    Some(inner)
}

/// The `UpdatedAtField` constructor for an `#[dinoco(updated_at)]` field:
/// `date` for `NaiveDate`, `timestamp` for `DateTime`, `None` otherwise.
fn updated_at_operation(ty: &Type) -> Option<syn::Ident> {
    let ty = option_inner(ty).unwrap_or(ty);
    let Type::Path(path) = ty else {
        return None;
    };

    match path.path.segments.last()?.ident.to_string().as_str() {
        "NaiveDate" => Some(format_ident!("date")),
        "DateTime" => Some(format_ident!("timestamp")),
        _ => None,
    }
}

fn option_inner(ty: &Type) -> Option<&Type> {
    let Type::Path(type_path) = ty else {
        return None;
    };

    let segment = type_path.path.segments.last()?;

    if segment.ident != "Option" {
        return None;
    }

    let PathArguments::AngleBracketed(args) = &segment.arguments else {
        return None;
    };

    let GenericArgument::Type(inner) = args.args.first()? else {
        return None;
    };

    Some(inner)
}

fn box_inner(ty: &Type) -> Option<&Type> {
    let Type::Path(type_path) = ty else {
        return None;
    };
    let segment = type_path.path.segments.last()?;
    if segment.ident != "Box" {
        return None;
    }
    let PathArguments::AngleBracketed(args) = &segment.arguments else {
        return None;
    };
    let GenericArgument::Type(inner) = args.args.first()? else {
        return None;
    };
    Some(inner)
}

/// Moves the value at `index` out of the owned MySQL `row`. A conversion
/// failure fails the row instead of panicking.
fn mysql_row_value(ty: &Type, is_option: bool, index: proc_macro2::TokenStream) -> proc_macro2::TokenStream {
    let ty = option_inner(ty).unwrap_or(ty);

    if !is_datetime(ty) {
        return quote! { ::dinoco::mysql_take(&mut row, #index)? };
    }

    if is_option {
        quote! {
            ::dinoco::mysql_take::<::core::option::Option<::dinoco::chrono::NaiveDateTime>>(&mut row, #index)?
                .map(|value| value.and_utc())
        }
    } else {
        quote! {
            ::dinoco::mysql_take::<::dinoco::chrono::NaiveDateTime>(&mut row, #index)?.and_utc()
        }
    }
}

fn postgres_row_value(ty: &Type, is_option: bool, index: proc_macro2::TokenStream) -> proc_macro2::TokenStream {
    let ty = option_inner(ty).unwrap_or(ty);

    if !is_datetime(ty) {
        return quote! { row.try_get(#index).ok()? };
    }

    if is_option {
        quote! { ::dinoco::postgres_optional_datetime_at(row, #index)? }
    } else {
        quote! { ::dinoco::postgres_datetime_at(row, #index)? }
    }
}

fn is_datetime(ty: &Type) -> bool {
    matches!(ty, Type::Path(path) if path.path.segments.last().is_some_and(|segment| segment.ident == "DateTime"))
}

/// Whether a value of `ty` can be moved into a `DinocoValue`, leaving its
/// `Default` behind: `String`, `dinoco::Uuid`, `Vec<u8>` and
/// `serde_json::Value`.
fn is_movable_value(ty: &Type) -> bool {
    let Type::Path(type_path) = ty else {
        return false;
    };
    if type_path.qself.is_some() {
        return false;
    }

    let segments = &type_path.path.segments;
    let Some(last) = segments.last() else {
        return false;
    };
    let is = |name: &str| last.ident == name;
    let has_segment = |name: &str| segments.iter().any(|segment| segment.ident == name);

    (is("String") && last.arguments.is_none())
        || (is("Uuid") && has_segment("dinoco") && last.arguments.is_none())
        || (is("Value") && has_segment("serde_json"))
        || (is("Vec") && vec_inner(ty).is_some_and(is_u8))
}

fn is_custom_type(ty: &Type) -> bool {
    let Type::Path(type_path) = ty else {
        return false;
    };

    let Some(segment) = type_path.path.segments.last() else {
        return false;
    };

    let ident = segment.ident.to_string();

    if is_known_scalar_type_ident(&ident) {
        return false;
    }

    if let Some(first_segment) = type_path.path.segments.first()
        && matches!(first_segment.ident.to_string().as_str(), "dinoco" | "chrono" | "serde_json" | "uuid")
    {
        return false;
    }

    if ident.ends_with("Id")
        || ident.ends_with("ID")
        || ident.ends_with("Uuid")
        || ident.ends_with("UUID")
        || ident.ends_with("Snowflake")
        || ident.ends_with("Date")
        || ident.ends_with("DateTime")
        || ident.ends_with("Json")
    {
        return false;
    }

    if ident.chars().all(|ch| ch.is_uppercase() || ch == '_' || ch.is_ascii_digit()) {
        return false;
    }

    true
}

fn is_known_scalar_type_ident(ident: &str) -> bool {
    matches!(
        ident,
        "String"
            | "str"
            | "bool"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "isize"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "usize"
            | "f32"
            | "f64"
            | "Vec"
            | "Option"
            | "Uuid"
            | "RawUuid"
            | "Snowflake"
            | "DateTimeUtc"
            | "NaiveDate"
            | "JsonValue"
            | "Value"
    )
}

fn is_u8(ty: &Type) -> bool {
    let Type::Path(type_path) = ty else {
        return false;
    };

    type_path.path.segments.last().is_some_and(|segment| segment.ident == "u8")
}

fn is_string(ty: &Type) -> bool {
    let Type::Path(type_path) = ty else {
        return false;
    };

    type_path.path.segments.last().is_some_and(|segment| segment.ident == "String" || segment.ident == "Uuid")
}

fn to_snake_case(value: &str) -> String {
    let mut out = String::new();
    let chars = value.chars().collect::<Vec<_>>();

    for (index, ch) in chars.iter().copied().enumerate() {
        if ch.is_uppercase() {
            let previous_is_lowercase_or_digit =
                index > 0 && (chars[index - 1].is_lowercase() || chars[index - 1].is_ascii_digit());
            let starts_word_after_acronym = index > 0
                && chars[index - 1].is_uppercase()
                && chars.get(index + 1).is_some_and(|next| next.is_lowercase());
            if previous_is_lowercase_or_digit || starts_word_after_acronym {
                out.push('_');
            }

            for lower in ch.to_lowercase() {
                out.push(lower);
            }
        } else {
            out.push(ch);
        }
    }

    out
}
