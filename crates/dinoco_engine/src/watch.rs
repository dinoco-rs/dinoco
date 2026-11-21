//! Shared pieces of `dinoco::watch`: change data capture read from the
//! database log (the PostgreSQL WAL or the MySQL binlog), never from Dinoco's
//! own methods, so every writer is seen.

/// Longest identifier PostgreSQL keeps (NAMEDATALEN - 1).
const POSTGRES_IDENTIFIER_BYTES: usize = 63;

/// The PostgreSQL publication that carries the changes of `table`: one per
/// table declaring `@@with_watch_changes`, created and dropped by the CLI, so
/// a watch only receives the changes of its own table.
///
/// Cut to PostgreSQL's identifier limit the way the server cuts it, so the
/// CLI and the runtime always agree on the stored name.
pub fn watch_publication_name(table: &str) -> String {
    let mut name = String::with_capacity("dinoco_watch_".len() + table.len());
    name.push_str("dinoco_watch_");
    name.push_str(table);
    if name.len() > POSTGRES_IDENTIFIER_BYTES {
        let mut end = POSTGRES_IDENTIFIER_BYTES;
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        name.truncate(end);
    }
    name
}

/// One row change read from the database log, before it is decoded into a
/// model. `R` is the backend's raw row.
#[cfg(feature = "watch")]
#[derive(Debug, Clone)]
pub enum WatchedChange<R> {
    Insert(R),
    Update { before: R, after: R },
    Delete(R),
}

/// The database cannot stream the watched table yet: a server setting, the
/// table's publication or its replica identity is missing. The message says
/// what to change.
#[cfg(feature = "watch")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchSetupError(pub String);

#[cfg(feature = "watch")]
impl std::fmt::Display for WatchSetupError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

#[cfg(feature = "watch")]
impl std::error::Error for WatchSetupError {}

/// A model whose changes `dinoco::watch` can stream: one whose schema model
/// declares `@@with_watch_changes`. Implemented by `#[derive(Entity)]` for
/// structs marked `#[dinoco(watch_changes)]`.
#[cfg(feature = "watch")]
#[diagnostic::on_unimplemented(
    message = "`{Self}` does not declare @@with_watch_changes",
    note = "add @@with_watch_changes to the model in schema.dinoco, then run `dinoco migrate generate`"
)]
pub trait DinocoWatch: crate::DinocoEntity + crate::DinocoRowModel {
    /// Decodes a row of the PostgreSQL logical replication stream.
    #[cfg(feature = "postgres")]
    fn from_postgres_watch_row(row: &crate::PostgresWatchRow) -> Option<Self>;
}

#[cfg(test)]
mod tests {
    use super::watch_publication_name;

    #[test]
    fn publication_names_fit_postgres_identifiers() {
        assert_eq!(watch_publication_name("accounts"), "dinoco_watch_accounts");

        let long = "a".repeat(80);
        let name = watch_publication_name(&long);
        assert_eq!(name.len(), 63);
        assert!(name.starts_with("dinoco_watch_aaa"));

        // Never splits a multi-byte character.
        let accented = "é".repeat(40);
        let name = watch_publication_name(&accented);
        assert!(name.len() <= 63);
        assert!(name.is_char_boundary(name.len()));
    }
}
