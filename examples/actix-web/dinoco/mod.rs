#![allow(unused)]

pub mod models;

pub use models::*;

/// The databases the workspace connects to, to name one in
/// `connect().database(...)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Database {
    Main,
}

impl ::dinoco::DatabaseName for Database {
    fn database_name(&self) -> &str {
        match self {
            Self::Main => "Main",
        }
    }
}

const DATABASE_MAIN: ::dinoco::DatabaseSpec = ::dinoco::DatabaseSpec {
    name: "Main",
    kind: "sqlite",
    connection: "direct",
    database_url: "DATABASE_URL",
    replication_url: None,
    read_replicas: &[],
    fallback: None,
};

const DATABASES: &[::dinoco::DatabaseSpec] = &[DATABASE_MAIN];

/// Connects to every database of the workspace; await it for the client.
/// Pool sizes and the query logger are set on the returned builder:
/// `connect().max_connections(20).with_logger(true).await?`.
///
/// When this crate is compiled for its own tests (`cfg(test)`), it creates
/// [`connect_test`]'s databases instead, so code under test never reaches
/// the real ones.
pub fn connect() -> ::dinoco::Connect {
    if cfg!(test) {
        return connect_test();
    }
    connect_database()
}

/// Fresh in-memory SQLite databases with every table of the workspace,
/// isolated from every other call. See `dinoco::create_test_ambient`.
pub fn connect_test() -> ::dinoco::Connect {
    let schema = concat!(env!("CARGO_MANIFEST_DIR"), "/dinoco/schema.dinoco");
    let ambient = ::dinoco::TestAmbient::new().schema(schema);
    connect_database().test_ambient(ambient)
}

/// Connects to the workspace's databases, even under `cfg(test)`.
pub fn connect_database() -> ::dinoco::Connect {
    ::dinoco::Connect::new(DATABASES)
}
