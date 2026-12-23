use std::convert::Infallible;
use std::fmt;

use dinoco_engine::{ConstraintDetails, DatabaseConstraintError, DatabaseError, is_decode_error};

macro_rules! operation_error {
    ($name:ident, $label:literal) => {
        #[derive(Debug, thiserror::Error)]
        pub enum $name {
            #[error("invalid operation: {0}")]
            InvalidOperation(String),
            #[error("database row decode failed: {0}")]
            Decode(#[source] DatabaseError),
            #[error("database constraint violation ({kind:?}): {source}")]
            Constraint {
                kind: DatabaseConstraintError,
                #[source]
                source: DatabaseError,
            },
            #[error("database error: {0}")]
            Database(#[source] DatabaseError),
        }

        impl $name {
            pub(crate) fn from_database(error: anyhow::Error) -> Self {
                if is_decode_error(&error) {
                    return Self::Decode(DatabaseError::new(error));
                }
                let error = DatabaseError::new(error);
                if let Some(kind) = error.constraint() {
                    Self::Constraint { kind, source: error }
                } else {
                    Self::Database(error)
                }
            }
        }
    };
}

/// Failures produced by `insert_into` and `insert_many`.
///
/// Constraint violations get one variant per kind, carrying the table,
/// constraint name, and columns the driver reported (see
/// [`ConstraintDetails`]); the original driver error stays in `source`.
#[derive(Debug, thiserror::Error)]
pub enum CreateError {
    #[error("invalid operation: {0}")]
    InvalidOperation(String),

    #[error("unique constraint violated{}: {source}", violation_target(.table, .constraint, .columns))]
    UniqueViolation {
        table: Option<String>,
        constraint: Option<String>,
        columns: Vec<String>,
        #[source]
        source: DatabaseError,
    },

    #[error("foreign key constraint violated{}: {source}", violation_target(.table, .constraint, .columns))]
    ForeignKeyViolation {
        table: Option<String>,
        constraint: Option<String>,
        columns: Vec<String>,
        #[source]
        source: DatabaseError,
    },

    #[error("not null constraint violated{}: {source}", violation_target(.table, .constraint, .columns))]
    NotNullViolation {
        table: Option<String>,
        constraint: Option<String>,
        columns: Vec<String>,
        #[source]
        source: DatabaseError,
    },

    #[error("check constraint violated{}: {source}", violation_target(.table, .constraint, .columns))]
    CheckViolation {
        table: Option<String>,
        constraint: Option<String>,
        columns: Vec<String>,
        #[source]
        source: DatabaseError,
    },

    #[error("record from table `{table}` could not be returned after insert")]
    NotReturned { table: &'static str },

    #[error("database row decode failed: {0}")]
    Decode(#[source] DatabaseError),

    #[error("database error: {0}")]
    Database(#[source] DatabaseError),
}

impl CreateError {
    pub(crate) fn from_database(error: anyhow::Error) -> Self {
        if is_decode_error(&error) {
            return Self::Decode(DatabaseError::new(error));
        }

        let source = DatabaseError::new(error);
        let Some(kind) = source.constraint() else {
            return Self::Database(source);
        };
        let ConstraintDetails { table, constraint, columns } = source.constraint_details().clone();

        match kind {
            DatabaseConstraintError::UniqueViolation => Self::UniqueViolation { table, constraint, columns, source },
            DatabaseConstraintError::ForeignKeyViolation => {
                Self::ForeignKeyViolation { table, constraint, columns, source }
            }
            DatabaseConstraintError::NotNullViolation => Self::NotNullViolation { table, constraint, columns, source },
            DatabaseConstraintError::CheckViolation => Self::CheckViolation { table, constraint, columns, source },
        }
    }

    /// The portable constraint category, when the insert violated one.
    pub fn constraint(&self) -> Option<DatabaseConstraintError> {
        match self {
            Self::UniqueViolation { .. } => Some(DatabaseConstraintError::UniqueViolation),
            Self::ForeignKeyViolation { .. } => Some(DatabaseConstraintError::ForeignKeyViolation),
            Self::NotNullViolation { .. } => Some(DatabaseConstraintError::NotNullViolation),
            Self::CheckViolation { .. } => Some(DatabaseConstraintError::CheckViolation),
            _ => None,
        }
    }

    pub fn is_unique_violation(&self) -> bool {
        matches!(self, Self::UniqueViolation { .. })
    }

    /// Columns involved in a constraint violation, as reported by the driver.
    pub fn columns(&self) -> &[String] {
        match self {
            Self::UniqueViolation { columns, .. }
            | Self::ForeignKeyViolation { columns, .. }
            | Self::NotNullViolation { columns, .. }
            | Self::CheckViolation { columns, .. } => columns,
            _ => &[],
        }
    }

    /// The underlying database error, when the failure came from the driver.
    pub fn database_error(&self) -> Option<&DatabaseError> {
        match self {
            Self::UniqueViolation { source, .. }
            | Self::ForeignKeyViolation { source, .. }
            | Self::NotNullViolation { source, .. }
            | Self::CheckViolation { source, .. } => Some(source),
            Self::Decode(source) | Self::Database(source) => Some(source),
            Self::InvalidOperation(_) | Self::NotReturned { .. } => None,
        }
    }
}

fn violation_target(table: &Option<String>, constraint: &Option<String>, columns: &[String]) -> String {
    let mut target = String::new();

    if let Some(table) = table {
        target.push_str(&format!(" on `{table}`"));
    }
    if !columns.is_empty() {
        target.push_str(&format!(" ({})", columns.join(", ")));
    }
    if let Some(constraint) = constraint {
        target.push_str(&format!(" [{constraint}]"));
    }

    target
}

operation_error!(UpdateError, "update");
operation_error!(DeleteError, "delete");

/// Failures produced by `find_and_update` and other single-row atomic
/// mutations.
#[derive(Debug, thiserror::Error)]
pub enum AtomicUpdateError {
    #[error("no row satisfied the atomic update conditions")]
    RowNotAffected,

    #[error("find_and_update requires at least one update operation")]
    EmptyUpdate,

    #[error("field `{0}` is updated more than once in one statement")]
    DuplicateField(&'static str),

    #[error("failed to decode the row returned by the atomic update: {0}")]
    Decode(#[source] DatabaseError),

    #[error("atomic update violated a database constraint ({kind:?}): {source}")]
    Constraint {
        kind: DatabaseConstraintError,
        #[source]
        source: DatabaseError,
    },

    #[error("atomic update database error: {0}")]
    Database(#[source] DatabaseError),
}

/// Failures produced by `transaction(...)` and `transaction_with_error(...)`.
///
/// `E` is the custom error type of `transaction_with_error`: returning
/// `Err(TransactionError::Custom(error))` from its closure rolls the
/// transaction back and hands `error` to the caller, to be matched like any
/// other variant. `transaction(...)` has no custom errors, so its result uses
/// the default, [`Infallible`].
#[derive(Debug)]
pub enum TransactionError<E = Infallible> {
    /// BEGIN failed. On a client with several databases, a database's
    /// transaction begins at the closure's first query there; the closure
    /// failed because of it, and every other database rolled back.
    Begin(DatabaseError),
    Create(CreateError),
    Update(UpdateError),
    Delete(DeleteError),
    AtomicUpdate(AtomicUpdateError),
    Operation(anyhow::Error),
    Custom(E),
    Commit(DatabaseError),
    /// A transaction across databases: a database failed to prepare its part
    /// (phase one of the two-phase commit), so every database rolled back.
    Prepare(DatabaseError),
    /// A transaction across databases passed its commit point, then some
    /// databases failed to commit their part while the others committed.
    /// Each database in `pending` names how to finish it.
    PartialCommit {
        /// The databases whose part committed.
        committed: Vec<String>,
        pending: Vec<PendingCommit>,
        /// The first commit that failed.
        source: DatabaseError,
    },
    RollbackFailed {
        source: Box<TransactionError<E>>,
        rollback_error: DatabaseError,
    },
}

/// A database whose part of a transaction across databases didn't commit:
/// see [`TransactionError::PartialCommit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingCommit {
    pub database: String,
    /// The id the database keeps the prepared part under (PostgreSQL,
    /// MySQL), until it is finished by hand: `COMMIT PREPARED 'id'` or
    /// `ROLLBACK PREPARED 'id'` on PostgreSQL (listed in
    /// `pg_prepared_xacts`), `XA COMMIT 'id'` or `XA ROLLBACK 'id'` on MySQL
    /// (listed by `XA RECOVER`). `None` for a database that can't prepare
    /// (SQLite), whose part rolled back.
    pub prepared_id: Option<String>,
}

// Written by hand: `thiserror` would bound these impls on
// `Box<TransactionError<E>>` itself (through `RollbackFailed`), which never
// resolves.
impl<E: fmt::Display> fmt::Display for TransactionError<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Begin(error) => write!(formatter, "failed to begin transaction: {error}"),
            Self::Create(error) => write!(formatter, "create failed: {error}"),
            Self::Update(error) => write!(formatter, "update failed: {error}"),
            Self::Delete(error) => write!(formatter, "delete failed: {error}"),
            Self::AtomicUpdate(error) => write!(formatter, "atomic update failed: {error}"),
            Self::Operation(error) => write!(formatter, "transaction operation failed: {error}"),
            Self::Custom(error) => error.fmt(formatter),
            Self::Commit(error) => write!(formatter, "failed to commit transaction: {error}"),
            Self::Prepare(error) => write!(formatter, "failed to prepare transaction, rolled back: {error}"),
            Self::PartialCommit { committed, pending, source } => {
                let names = |names: &mut dyn Iterator<Item = &str>| {
                    names.map(|name| format!("`{name}`")).collect::<Vec<_>>().join(", ")
                };
                let pending = names(&mut pending.iter().map(|pending| pending.database.as_str()));
                if committed.is_empty() {
                    write!(formatter, "transaction prepared but not committed on {pending}: {source}")
                } else {
                    let committed = names(&mut committed.iter().map(String::as_str));
                    write!(formatter, "transaction committed on {committed} but not on {pending}: {source}")
                }
            }
            Self::RollbackFailed { source, rollback_error } => {
                write!(formatter, "rollback failed after `{source}`: {rollback_error}")
            }
        }
    }
}

impl<E: fmt::Debug + fmt::Display> std::error::Error for TransactionError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Begin(error) | Self::Commit(error) | Self::Prepare(error) => Some(error),
            Self::PartialCommit { source, .. } => Some(source),
            Self::RollbackFailed { rollback_error, .. } => Some(rollback_error),
            Self::Create(error) => Some(error),
            Self::Update(error) => Some(error),
            Self::Delete(error) => Some(error),
            Self::AtomicUpdate(error) => Some(error),
            Self::Operation(error) => Some(error.as_ref()),
            Self::Custom(_) => None,
        }
    }
}

impl TransactionError {
    /// The same failure, for a closure with custom errors of type `E`.
    pub(crate) fn widen<E>(self) -> TransactionError<E> {
        match self {
            Self::Begin(error) => TransactionError::Begin(error),
            Self::Create(error) => TransactionError::Create(error),
            Self::Update(error) => TransactionError::Update(error),
            Self::Delete(error) => TransactionError::Delete(error),
            Self::AtomicUpdate(error) => TransactionError::AtomicUpdate(error),
            Self::Operation(error) => TransactionError::Operation(error),
            Self::Custom(never) => match never {},
            Self::Commit(error) => TransactionError::Commit(error),
            Self::Prepare(error) => TransactionError::Prepare(error),
            Self::PartialCommit { committed, pending, source } => {
                TransactionError::PartialCommit { committed, pending, source }
            }
            Self::RollbackFailed { source, rollback_error } => {
                TransactionError::RollbackFailed { source: Box::new(source.widen()), rollback_error }
            }
        }
    }
}

impl<E> From<CreateError> for TransactionError<E> {
    fn from(error: CreateError) -> Self {
        Self::Create(error)
    }
}

impl<E> From<UpdateError> for TransactionError<E> {
    fn from(error: UpdateError) -> Self {
        Self::Update(error)
    }
}

impl<E> From<DeleteError> for TransactionError<E> {
    fn from(error: DeleteError) -> Self {
        Self::Delete(error)
    }
}

impl<E> From<AtomicUpdateError> for TransactionError<E> {
    fn from(error: AtomicUpdateError) -> Self {
        Self::AtomicUpdate(error)
    }
}

/// Lets `?` propagate reads and other `anyhow::Result` operations inside a
/// transaction closure; Dinoco's typed operation errors keep their variant.
impl<E> From<anyhow::Error> for TransactionError<E> {
    fn from(error: anyhow::Error) -> Self {
        Self::from_operation(error)
    }
}

impl<E> TransactionError<E> {
    pub(crate) fn from_operation(error: anyhow::Error) -> Self {
        if error.is::<AtomicUpdateError>() {
            return Self::AtomicUpdate(error.downcast().expect("checked atomic update error"));
        }
        if error.is::<CreateError>() {
            return Self::Create(error.downcast().expect("checked create error"));
        }
        if error.is::<UpdateError>() {
            return Self::Update(error.downcast().expect("checked update error"));
        }
        if error.is::<DeleteError>() {
            return Self::Delete(error.downcast().expect("checked delete error"));
        }
        Self::Operation(error)
    }
}

impl AtomicUpdateError {
    pub(crate) fn from_database(error: anyhow::Error) -> Self {
        if is_decode_error(&error) {
            return Self::Decode(DatabaseError::new(error));
        }

        let error = DatabaseError::new(error);
        if let Some(kind) = error.constraint() {
            Self::Constraint { kind, source: error }
        } else {
            Self::Database(error)
        }
    }
}
