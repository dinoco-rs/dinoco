mod aggregate;
mod client;
mod connect;
mod count;
mod error;
mod fields;
mod hooks;
mod insert;
mod methods;
mod order_by;
mod projection;
mod read;
mod relation;
mod runtime_struct;
mod seed;
mod testing;
mod transaction;
mod update;
#[cfg(feature = "watch")]
mod watch;

/// Everything `dinoco/transform.rs` uses — `DinocoTransformer`, `Transformer`,
/// the syntax tree of the generated code (`Schema`, `Model`, `Field`, `Enum`,
/// `Attribute`, `Type`, `ImplBlock`, `Method`, ...) and the `quote!` macro — so
/// a project only depends on `dinoco`:
///
/// ```ignore
/// use dinoco::codegen::*;
/// ```
#[cfg(feature = "cli")]
pub mod codegen {
    pub use dinoco_codegen::prelude;
    pub use dinoco_codegen::prelude::*;
}

/// What the Dinoco runner (`dinoco/.runner/`) calls besides the seed: the
/// schema compiler and the code generator, so the runner depends on `dinoco`
/// alone, the same `dinoco` as the application.
#[cfg(feature = "cli")]
#[doc(hidden)]
pub mod __runner {
    pub use dinoco_codegen;
    pub use dinoco_compiler;
}

pub use anyhow;
pub use async_trait::async_trait;
pub use dinoco_derives::{DinocoEnum, DinocoRuntimeEnum, DinocoRuntimeStruct, Entity, EntityExtend, Extend};
pub use dinoco_engine::*;
#[doc(hidden)]
pub use dinoco_engine::{__dinoco_mysql, __dinoco_pluck_column, __dinoco_postgres, __dinoco_sqlite, __dinoco_watch};
pub use serde;

pub use aggregate::*;
pub use client::{DatabaseClient, DatabaseName, DinocoClient, Route};
pub use connect::{Connect, DatabaseOptions, DatabaseSpec};
pub use count::*;
pub use error::*;
pub use fields::*;
pub(crate) use hooks::*;
pub use insert::*;
pub use methods::*;
pub use order_by::*;
pub(crate) use projection::*;
pub use read::*;
pub use relation::*;
pub use runtime_struct::*;
pub use seed::__run_seed;
pub use testing::*;
pub use transaction::*;
pub use update::*;
#[cfg(feature = "watch")]
pub use watch::*;
