//! Keeps the database ready for `dinoco::watch`.
//!
//! The models that declare `@@with_watch_changes` decide what is set up; the
//! live database decides what already is, so adding the attribute creates the
//! setup and removing it from every model deletes it. Nothing is written to
//! migration files: the replication user's password comes from the
//! environment and must never be committed. `migrate generate` and
//! `migrate run` call [`sync`] once their migrations are applied.
//!
//! - PostgreSQL: one publication per watched table (`dinoco_watch_<table>`),
//!   the table logging full rows (`REPLICA IDENTITY FULL`), and a role with
//!   `LOGIN REPLICATION` for `config.replication_url`.
//! - MySQL: a user with `REPLICATION SLAVE, REPLICATION CLIENT` and `SELECT`
//!   on the watched tables. The binlog format is a server setting, checked
//!   and reported.
//! - SQLite has no change log; the attribute is ignored with a warning.

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

use anyhow::Context;
use dinoco_compiler::{ConfigValue, Schema};
use dinoco_engine::mysql_async::prelude::Queryable;
use dinoco_engine::{MySqlAdapter, PostgresAdapter, tokio_postgres, watch_publication_name};

use crate::db::{CliDatabase, escape_mysql_literal, escape_sql_literal, mysql_identifier, postgres_identifier};
use crate::error::{CliError, WithCliError};
use crate::schema::RuntimeConfig;
use crate::sql::model_table_name;
use crate::ui::{self, Change};

/// Marks the replication users Dinoco created (a role comment on PostgreSQL,
/// a user comment on MySQL): only those are dropped when no model watches
/// any more.
pub const REPLICATION_USER_COMMENT: &str = "dinoco replication user";

/// The tables of the models that declare `@@with_watch_changes`, sorted.
pub fn watched_tables(schema: &Schema) -> Vec<String> {
    let tables = schema.models().filter(|model| model.watches_changes()).map(model_table_name);
    tables.collect::<BTreeSet<_>>().into_iter().collect()
}

/// Brings the database's watch setup in line with `schema`, printing what
/// changed.
pub async fn sync(db: &CliDatabase, schema: &Schema, config: &RuntimeConfig) -> anyhow::Result<()> {
    let tables = watched_tables(schema);
    let changes = match db {
        CliDatabase::Postgres(adapter) => sync_postgres(adapter, schema, config, &tables).await?,
        CliDatabase::PgBouncer(adapter) => sync_postgres(adapter.inner(), schema, config, &tables).await?,
        CliDatabase::Mysql(adapter) => sync_mysql(adapter, schema, config, &tables).await?,
        CliDatabase::Sqlite(_) => {
            if !tables.is_empty() {
                ui::warning("SQLite has no change log to stream: @@with_watch_changes is ignored for this database.");
            }
            Vec::new()
        }
    };

    if !changes.is_empty() {
        ui::heading("Watch");
        for (kind, change) in &changes {
            ui::change(*kind, change);
        }
        ui::blank();
    }
    Ok(())
}

/// The user `config.replication_url` names, and its password.
struct ReplicationUser {
    name: String,
    password: Option<String>,
}

/// Reads `config.replication_url` from the environment. Only called when a
/// model watches, so the variable is required then.
fn replication_url(schema: &Schema) -> anyhow::Result<String> {
    let env = schema
        .config()
        .and_then(|config| config.entries.iter().find(|entry| entry.key == "replication_url"))
        .and_then(|entry| match &entry.value {
            ConfigValue::Env(name) => Some(name.as_str()),
            _ => None,
        })
        .ok_or_else(|| {
            CliError::failure("Models declare @@with_watch_changes, but the config block has no `replication_url`.")
                .hint("Add replication_url = env(\"REPLICATION_DATABASE_URL\") to the config block.")
        })?;
    std::env::var(env).map_err(|_| {
        CliError::failure(format!("The environment variable `{env}` is not set."))
            .reason("config.replication_url reads from it the user `dinoco::watch` connects as, which Dinoco creates.")
            .hint(format!("Set {env} in your environment or in a .env file in the project root."))
            .into()
    })
}

/// The user and password of a PostgreSQL URL. `tokio-postgres` does not know
/// the `verify-*` TLS modes, which do not matter here.
fn postgres_user(url: &str) -> anyhow::Result<ReplicationUser> {
    let url = url.replace("sslmode=verify-full", "sslmode=require").replace("sslmode=verify-ca", "sslmode=require");
    let config = tokio_postgres::Config::from_str(&url).context("the replication URL is not a valid PostgreSQL URL")?;
    let name = config.get_user().context("the replication URL has no user")?.to_owned();
    let password = config.get_password().map(|password| String::from_utf8_lossy(password).into_owned());
    Ok(ReplicationUser { name, password })
}

fn mysql_user(url: &str) -> anyhow::Result<ReplicationUser> {
    let opts =
        dinoco_engine::mysql_async::Opts::from_url(url).context("the replication URL is not a valid MySQL URL")?;
    let name = opts.user().context("the replication URL has no user")?.to_owned();
    Ok(ReplicationUser { name, password: opts.pass().map(str::to_owned) })
}

fn quote_literal(value: &str) -> String {
    format!("'{}'", escape_sql_literal(value))
}

async fn sync_postgres(
    adapter: &PostgresAdapter,
    schema: &Schema,
    config: &RuntimeConfig,
    tables: &[String],
) -> anyhow::Result<Vec<(Change, String)>> {
    let conn = adapter.pool.get().await.context("failed to get postgres connection from pool")?;
    let mut changes = Vec::new();

    let mut publications = BTreeMap::<String, &str>::new();
    for table in tables {
        let publication = watch_publication_name(table);
        if let Some(other) = publications.insert(publication.clone(), table) {
            return Err(CliError::failure(format!(
                "Tables `{other}` and `{table}` share the publication name `{publication}`."
            ))
            .reason("PostgreSQL keeps 63 bytes of a name, and both names only differ after that.")
            .hint("Rename one of the tables with @@table_name(\"...\").")
            .into());
        }
    }

    let mut live = BTreeMap::<String, Vec<String>>::new();
    for row in conn
        .query(
            "SELECT p.pubname, pt.tablename FROM pg_catalog.pg_publication p \
             LEFT JOIN pg_catalog.pg_publication_tables pt ON pt.pubname = p.pubname AND pt.schemaname = 'public' \
             WHERE p.pubname LIKE 'dinoco\\_watch\\_%'",
            &[],
        )
        .await?
    {
        let tables = live.entry(row.try_get(0)?).or_default();
        if let Some(table) = row.try_get::<_, Option<String>>(1)? {
            tables.push(table);
        }
    }
    let identities = conn
        .query(
            "SELECT c.relname, c.relreplident::text FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = 'public' AND c.relkind IN ('r', 'p')",
            &[],
        )
        .await?
        .into_iter()
        .map(|row| Ok((row.try_get::<_, String>(0)?, row.try_get::<_, String>(1)?)))
        .collect::<anyhow::Result<BTreeMap<_, _>>>()?;

    let mut statements = Vec::new();
    let mut published = Vec::new();
    for (publication, table) in &publications {
        let Some(identity) = identities.get(*table) else {
            ui::warning(format!("Table `{table}` does not exist yet, so it was not set up for watching."));
            continue;
        };
        published.push(*table);
        let target = format!("public.{}", postgres_identifier(table));
        match live.get(publication) {
            None => {
                statements.push(format!(
                    "CREATE PUBLICATION {} FOR TABLE {target} WITH (publish = 'insert, update, delete')",
                    postgres_identifier(publication)
                ));
                changes.push((Change::Add, format!("Watch `{table}` (publication {publication})")));
            }
            // The table was dropped and created again since.
            Some(live_tables) if !live_tables.iter().any(|live_table| live_table == *table) => {
                statements.push(format!("ALTER PUBLICATION {} SET TABLE {target}", postgres_identifier(publication)));
                changes.push((Change::Modify, format!("Publish `{table}` again (publication {publication})")));
            }
            Some(_) => {}
        }
        if identity != "f" {
            statements.push(format!("ALTER TABLE {target} REPLICA IDENTITY FULL"));
            changes.push((Change::Modify, format!("Log full rows of `{table}` (REPLICA IDENTITY FULL)")));
        }
    }
    for (publication, live_tables) in &live {
        if publications.contains_key(publication) {
            continue;
        }
        statements.push(format!("DROP PUBLICATION IF EXISTS {}", postgres_identifier(publication)));
        for table in live_tables {
            if identities.get(table).is_some_and(|identity| identity == "f") {
                statements.push(format!("ALTER TABLE public.{} REPLICA IDENTITY DEFAULT", postgres_identifier(table)));
            }
        }
        let watched = live_tables.first().map_or(publication.as_str(), String::as_str);
        changes.push((Change::Remove, format!("Stop watching `{watched}` (publication {publication})")));
    }
    if !statements.is_empty()
        && let Err(error) = conn.batch_execute(&format!("BEGIN; {}; COMMIT;", statements.join("; "))).await
    {
        conn.batch_execute("ROLLBACK").await.ok();
        return Err(CliError::failure("The tables could not be set up for watching.")
            .detail("Database error", postgres_error(&error))
            .reason("Creating a publication takes the CREATE privilege on the database, and owning the tables.")
            .into());
    }

    if tables.is_empty() {
        drop_postgres_replication_users(&conn, &mut changes).await?;
        return Ok(changes);
    }

    let wal_level: String = conn.query_one("SELECT current_setting('wal_level')", &[]).await?.try_get(0)?;
    if wal_level != "logical" {
        ui::warning(format!(
            "PostgreSQL runs with wal_level = {wal_level}; watching needs logical. Run ALTER SYSTEM SET wal_level = \
             logical and restart the server."
        ));
    }

    let user = postgres_user(&replication_url(schema)?)?;
    if postgres_user(&config.database_url).is_ok_and(|main| main.name == user.name) {
        let replication: bool = conn
            .query_one("SELECT rolreplication OR rolsuper FROM pg_roles WHERE rolname = current_user", &[])
            .await?
            .try_get(0)?;
        if !replication {
            ui::warning(format!(
                "`{}` runs both migrations and watches but lacks REPLICATION; give watches a user of their own in \
                 replication_url, and Dinoco creates it.",
                user.name
            ));
        }
        return Ok(changes);
    }

    let role = postgres_identifier(&user.name);
    let password =
        user.password.as_deref().map(|password| format!(" PASSWORD {}", quote_literal(password))).unwrap_or_default();
    let existing = conn
        .query_opt("SELECT rolreplication AND rolcanlogin FROM pg_catalog.pg_roles WHERE rolname = $1", &[&user.name])
        .await?;
    let mut statements = match &existing {
        None => {
            changes.push((Change::Add, format!("Create the replication user `{}`", user.name)));
            vec![
                format!("CREATE ROLE {role} WITH LOGIN REPLICATION{password}"),
                format!("COMMENT ON ROLE {role} IS {}", quote_literal(REPLICATION_USER_COMMENT)),
            ]
        }
        Some(row) => {
            if !row.try_get::<_, bool>(0)? {
                changes.push((Change::Modify, format!("Let `{}` log in and replicate", user.name)));
            }
            // Keeps the password in line with the URL.
            vec![format!("ALTER ROLE {role} WITH LOGIN REPLICATION{password}")]
        }
    };
    let database: String = conn.query_one("SELECT current_database()", &[]).await?.try_get(0)?;
    statements.push(format!("GRANT CONNECT ON DATABASE {} TO {role}", postgres_identifier(&database)));
    statements.push(format!("GRANT USAGE ON SCHEMA public TO {role}"));
    // Exactly the watched tables: those no longer watched lose SELECT.
    statements.push(format!("REVOKE SELECT ON ALL TABLES IN SCHEMA public FROM {role}"));
    for table in published {
        statements.push(format!("GRANT SELECT ON TABLE public.{} TO {role}", postgres_identifier(table)));
    }
    if let Err(error) = conn.batch_execute(&format!("BEGIN; {}; COMMIT;", statements.join("; "))).await {
        conn.batch_execute("ROLLBACK").await.ok();
        return Err(CliError::failure(format!("The replication user `{}` could not be set up.", user.name))
            .detail("Database error", postgres_error(&error))
            .reason(
                "Creating a role with REPLICATION takes a superuser, or on PostgreSQL 16+ a role with CREATEROLE and \
                 REPLICATION.",
            )
            .hint(format!(
                "Run the migrations as such a user, or create the role yourself: CREATE ROLE {role} WITH LOGIN \
                 REPLICATION PASSWORD '...'; then grant it SELECT on the watched tables."
            ))
            .into());
    }
    Ok(changes)
}

async fn drop_postgres_replication_users(
    conn: &dinoco_engine::deadpool_postgres::Object,
    changes: &mut Vec<(Change, String)>,
) -> anyhow::Result<()> {
    let roles = conn
        .query(
            "SELECT rolname FROM pg_catalog.pg_roles WHERE shobj_description(oid, 'pg_authid') = $1",
            &[&REPLICATION_USER_COMMENT],
        )
        .await?;
    if roles.is_empty() {
        return Ok(());
    }
    let database: String = conn.query_one("SELECT current_database()", &[]).await?.try_get(0)?;
    for row in roles {
        let name: String = row.try_get(0)?;
        let role = postgres_identifier(&name);
        // Revokes what `sync_postgres` granted: `DROP OWNED BY` would need
        // membership in the role, which CREATEROLE alone does not give.
        // Privileges granted in another database (another workspace on the
        // same server) keep the role.
        let statements = format!(
            "BEGIN; REVOKE ALL ON ALL TABLES IN SCHEMA public FROM {role}; REVOKE ALL ON SCHEMA public FROM {role}; \
             REVOKE ALL ON DATABASE {} FROM {role}; DROP ROLE {role}; COMMIT;",
            postgres_identifier(&database)
        );
        match conn.batch_execute(&statements).await {
            Ok(()) => changes.push((Change::Remove, format!("Remove the replication user `{name}`"))),
            Err(error) => {
                conn.batch_execute("ROLLBACK").await.ok();
                ui::warning(format!("The replication user `{name}` was kept: {}", postgres_error(&error)));
            }
        }
    }
    Ok(())
}

/// The server's message of `error`, which `tokio-postgres` displays as
/// `db error` alone.
fn postgres_error(error: &tokio_postgres::Error) -> String {
    match error.as_db_error() {
        Some(db) => db.message().to_owned(),
        None => error.to_string(),
    }
}

async fn sync_mysql(
    adapter: &MySqlAdapter,
    schema: &Schema,
    config: &RuntimeConfig,
    tables: &[String],
) -> anyhow::Result<Vec<(Change, String)>> {
    let mut conn = adapter.pool.get_conn().await.context("failed to get mysql connection from pool")?;
    let mut changes = Vec::new();

    if tables.is_empty() {
        let users: Vec<(String, String)> = match conn
            .exec(
                "SELECT USER, HOST FROM information_schema.USER_ATTRIBUTES \
                 WHERE JSON_UNQUOTE(JSON_EXTRACT(ATTRIBUTE, '$.comment')) = ?",
                (REPLICATION_USER_COMMENT,),
            )
            .await
        {
            Ok(users) => users,
            // Without the privilege to list users there is nothing Dinoco
            // could drop either.
            Err(_) => return Ok(changes),
        };
        for (name, host) in users {
            let account = format!("'{}'@'{}'", escape_mysql_literal(&name), escape_mysql_literal(&host));
            match conn.query_drop(format!("DROP USER IF EXISTS {account}")).await {
                Ok(()) => changes.push((Change::Remove, format!("Remove the replication user `{name}`"))),
                Err(error) => ui::warning(format!("The replication user `{name}` was kept: {error}")),
            }
        }
        return Ok(changes);
    }

    let settings: Option<(i64, String, String)> =
        conn.query_first("SELECT @@log_bin, @@binlog_format, @@binlog_row_image").await?;
    if let Some((log_bin, format, image)) = settings {
        if log_bin != 1 {
            ui::warning("MySQL does not write a binary log (log_bin); watching needs it.");
        } else if !format.eq_ignore_ascii_case("ROW") || !image.eq_ignore_ascii_case("FULL") {
            ui::warning(format!(
                "MySQL logs with binlog_format = {format} and binlog_row_image = {image}; watching needs ROW and FULL."
            ));
        }
    }

    let database: String =
        conn.query_first("SELECT DATABASE()").await?.flatten().context("the URL names no database")?;
    let existing: BTreeSet<String> = conn
        .query::<String, _>(
            "SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND TABLE_TYPE = 'BASE TABLE'",
        )
        .await?
        .into_iter()
        .collect();
    let published = tables
        .iter()
        .filter(|table| {
            let exists = existing.contains(*table);
            if !exists {
                ui::warning(format!("Table `{table}` does not exist yet, so it was not set up for watching."));
            }
            exists
        })
        .collect::<Vec<_>>();

    let replication_url = replication_url(schema)?;
    let user = mysql_user(&replication_url)?;
    if mysql_user(&config.database_url).is_ok_and(|main| main.name == user.name) {
        return Ok(changes);
    }

    let account = format!("'{}'@'%'", escape_mysql_literal(&user.name));
    let identified = user
        .password
        .as_deref()
        .map(|password| format!(" IDENTIFIED BY '{}'", escape_mysql_literal(password)))
        .unwrap_or_default();
    // CREATE USER, which the setup needs anyway, shows other accounts here.
    let created: i64 = conn
        .exec_first(
            "SELECT COUNT(*) FROM information_schema.USER_ATTRIBUTES WHERE USER = ? AND HOST = '%'",
            (&user.name,),
        )
        .await
        .ok()
        .flatten()
        .unwrap_or(0);

    let setup_failed = || {
        CliError::failure(format!("The replication user `{}` could not be set up.", user.name))
            .reason("It takes CREATE USER, and REPLICATION SLAVE and REPLICATION CLIENT WITH GRANT OPTION.")
            .hint(format!(
                "Run the migrations as such a user, or create it yourself: CREATE USER {account} IDENTIFIED BY \
                 '...'; GRANT REPLICATION SLAVE, REPLICATION CLIENT ON *.* TO {account}; and SELECT on the \
                 watched tables."
            ))
    };
    for statement in [
        format!(
            "CREATE USER IF NOT EXISTS {account}{identified} COMMENT '{}'",
            escape_mysql_literal(REPLICATION_USER_COMMENT)
        ),
        // Keeps the password in line with the URL when the user existed.
        format!("ALTER USER {account}{identified}"),
        format!("GRANT REPLICATION SLAVE, REPLICATION CLIENT ON *.* TO {account}"),
    ] {
        conn.query_drop(statement).await.cli_error(setup_failed)?;
    }

    // Another account's table grants are hidden without SELECT on the
    // `mysql` schema, but every account sees its own: read them as the
    // replication user, now that its password matches the URL.
    let granted = match replication_table_grants(&replication_url, &database).await {
        Ok(tables) => tables,
        Err(error) => {
            ui::warning(format!(
                "Could not log in as `{}` to read its grants ({error}); tables that are no longer watched keep its \
                 SELECT.",
                user.name
            ));
            Vec::new()
        }
    };
    for table in published.iter().filter(|table| !granted.contains(table)) {
        let statement =
            format!("GRANT SELECT ON {}.{} TO {account}", mysql_identifier(&database), mysql_identifier(table));
        conn.query_drop(statement).await.cli_error(setup_failed)?;
        changes.push((Change::Add, format!("Watch `{table}`")));
    }
    for table in granted.iter().filter(|table| !published.contains(table)) {
        let statement =
            format!("REVOKE SELECT ON {}.{} FROM {account}", mysql_identifier(&database), mysql_identifier(table));
        conn.query_drop(statement).await.cli_error(setup_failed)?;
        changes.push((Change::Remove, format!("Stop watching `{table}`")));
    }
    if created == 0 {
        changes.insert(0, (Change::Add, format!("Create the replication user `{}`", user.name)));
    }
    Ok(changes)
}

/// The tables of `database` the user of `url` has SELECT on, read as that
/// user. It connects without a default database: a user created a moment
/// ago has no privilege on it yet.
async fn replication_table_grants(url: &str, database: &str) -> anyhow::Result<Vec<String>> {
    let opts = dinoco_engine::mysql_async::Opts::from_url(url)?;
    let opts = dinoco_engine::mysql_async::OptsBuilder::from_opts(opts).db_name(None::<String>);
    let mut conn = dinoco_engine::mysql_async::Conn::new(opts).await?;
    let tables = conn
        .exec(
            "SELECT TABLE_NAME FROM information_schema.TABLE_PRIVILEGES \
             WHERE TABLE_SCHEMA = ? AND PRIVILEGE_TYPE = 'SELECT'",
            (database,),
        )
        .await;
    conn.disconnect().await.ok();
    Ok(tables?)
}
