//! `dinoco db reset`: lists and drops every table and enum of a database
//! (foreign keys between them, the migration history and, on PostgreSQL,
//! watch publications included), only after two confirmations, and never
//! without a terminal. Each backend gets a database of its own: a reset of
//! the shared test database would break every other suite.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use dinoco_cli::commands::reset::{confirm_reset, confirmation_code};
use dinoco_cli::db::{CliDatabase, ResetContents};
use dinoco_cli::error::ErrorKind;
use dinoco_engine::{DinocoAdapter, MySqlAdapter, PostgresAdapter, SqliteAdapter};

const POSTGRES_ADMIN_URL: &str = "postgres://dinoco:dinoco@localhost:5432/dinoco";
const MYSQL_ADMIN_URL: &str = "mysql://dinoco:dinoco@localhost:3306/dinoco";
static NEXT_TEST_ID: AtomicU64 = AtomicU64::new(0);

fn unique(label: &str) -> String {
    format!("{label}_{}_{}", std::process::id(), NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed))
}

#[test]
fn both_confirmations_are_required() {
    let code = "12345678";
    assert!(confirm_reset(|| Ok(true), |_| Ok("12345678".to_string()), code).is_ok());
    assert!(confirm_reset(|| Ok(true), |_| Ok(" 12345678\n".to_string()), code).is_ok(), "surrounding spaces");

    let refused = confirm_reset(|| Ok(false), |_| panic!("the code is not asked after a no"), code).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Cancelled);

    let wrong = confirm_reset(|| Ok(true), |_| Ok("87654321".to_string()), code).unwrap_err();
    assert_eq!(wrong.kind(), ErrorKind::Cancelled);
    assert!(wrong.to_string().contains("did not match"), "{wrong}");

    let empty = confirm_reset(|| Ok(true), |_| Ok(String::new()), code).unwrap_err();
    assert_eq!(empty.kind(), ErrorKind::Cancelled);
}

#[test]
fn confirmation_codes_have_eight_digits() {
    let codes = (0..50).map(|_| confirmation_code()).collect::<Vec<_>>();
    for code in &codes {
        assert_eq!(code.len(), 8, "{code}");
        assert!(code.chars().all(|character| character.is_ascii_digit()), "{code}");
    }
    let distinct = codes.iter().collect::<std::collections::BTreeSet<_>>().len();
    assert!(distinct > 1, "codes must vary: {codes:?}");
}

/// Two tables joined by a foreign key (so the drop order matters), plus the
/// migration history.
const TABLES_SQL: [&str; 3] = [
    "CREATE TABLE dinoco_migrations (name VARCHAR(255) PRIMARY KEY)",
    "CREATE TABLE owner (id VARCHAR(36) PRIMARY KEY)",
    "CREATE TABLE pet (id VARCHAR(36) PRIMARY KEY, owner_id VARCHAR(36) REFERENCES owner (id))",
];

#[tokio::test]
async fn postgres_drops_tables_enums_and_watch_publications() -> anyhow::Result<()> {
    let name = unique("dinoco_reset");
    let admin = PostgresAdapter::direct(POSTGRES_ADMIN_URL).await?;
    admin.execute(&format!("CREATE DATABASE {name}"), &[]).await?;
    let outcome = async {
        let adapter = PostgresAdapter::direct(format!("postgres://dinoco:dinoco@localhost:5432/{name}")).await?;
        for sql in TABLES_SQL {
            adapter.execute(sql, &[]).await?;
        }
        adapter.execute("CREATE TYPE \"Mood\" AS ENUM ('Calm', 'Angry')", &[]).await?;
        adapter.execute("ALTER TABLE pet ADD COLUMN mood \"Mood\"", &[]).await?;
        adapter.execute("CREATE PUBLICATION dinoco_watch_pet FOR TABLE pet", &[]).await?;
        adapter.execute("INSERT INTO owner VALUES ('o1')", &[]).await?;
        adapter.execute("INSERT INTO pet VALUES ('p1', 'o1', 'Calm')", &[]).await?;

        let db = CliDatabase::Postgres(adapter);
        let contents = db.reset_contents().await?;
        assert_eq!(
            contents,
            ResetContents {
                tables: vec!["dinoco_migrations".into(), "owner".into(), "pet".into()],
                enums: vec!["Mood".into()],
                publications: vec!["dinoco_watch_pet".into()],
            }
        );
        db.reset(&contents).await?;
        assert!(db.reset_contents().await?.is_empty());
        // Nothing left to reset: a second reset is a no-op.
        db.reset(&ResetContents::default()).await?;
        anyhow::Ok(())
    }
    .await;
    admin.execute(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"), &[]).await?;
    outcome
}

#[tokio::test]
async fn mysql_drops_every_table() -> anyhow::Result<()> {
    let name = unique("dinoco_reset");
    let admin = MySqlAdapter::new(MYSQL_ADMIN_URL);
    admin.execute(&format!("CREATE DATABASE {name}"), &[]).await?;
    let outcome = async {
        let adapter = MySqlAdapter::new(format!("mysql://dinoco:dinoco@localhost:3306/{name}"));
        for sql in TABLES_SQL {
            adapter.execute(sql, &[]).await?;
        }
        adapter.execute("ALTER TABLE pet ADD COLUMN mood ENUM('Calm', 'Angry')", &[]).await?;
        adapter.execute("INSERT INTO owner VALUES ('o1')", &[]).await?;
        adapter.execute("INSERT INTO pet VALUES ('p1', 'o1', 'Calm')", &[]).await?;

        let db = CliDatabase::Mysql(adapter);
        let contents = db.reset_contents().await?;
        assert_eq!(contents.tables, ["dinoco_migrations", "owner", "pet"]);
        assert!(contents.enums.is_empty() && contents.publications.is_empty());
        db.reset(&contents).await?;
        assert!(db.reset_contents().await?.is_empty());

        // Foreign key checks are back on for the pooled connection.
        if let CliDatabase::Mysql(adapter) = &db {
            adapter.execute("CREATE TABLE a (id INT PRIMARY KEY)", &[]).await?;
            adapter
                .execute("CREATE TABLE b (id INT PRIMARY KEY, a_id INT, FOREIGN KEY (a_id) REFERENCES a (id))", &[])
                .await?;
            assert!(adapter.execute("INSERT INTO b VALUES (1, 99)", &[]).await.is_err());
        }
        anyhow::Ok(())
    }
    .await;
    admin.execute(&format!("DROP DATABASE IF EXISTS {name}"), &[]).await?;
    outcome
}

#[tokio::test]
async fn sqlite_drops_every_table_and_restores_foreign_keys() -> anyhow::Result<()> {
    let project = sqlite_project("drops")?;
    let url = project.join("dev.sqlite").to_string_lossy().to_string();
    let adapter = SqliteAdapter::new(url.clone()).await.map_err(anyhow::Error::msg)?;
    for sql in TABLES_SQL {
        adapter.execute(sql, &[]).await?;
    }
    adapter.execute("INSERT INTO owner VALUES ('o1')", &[]).await?;
    adapter.execute("INSERT INTO pet VALUES ('p1', 'o1')", &[]).await?;

    let db = CliDatabase::Sqlite(adapter);
    let contents = db.reset_contents().await?;
    assert_eq!(contents.tables, ["dinoco_migrations", "owner", "pet"]);
    db.reset(&contents).await?;
    assert!(db.reset_contents().await?.is_empty());

    if let CliDatabase::Sqlite(adapter) = &db {
        adapter.execute("CREATE TABLE a (id INTEGER PRIMARY KEY)", &[]).await?;
        adapter.execute("CREATE TABLE b (id INTEGER PRIMARY KEY, a_id INTEGER REFERENCES a (id))", &[]).await?;
        assert!(adapter.execute("INSERT INTO b VALUES (1, 99)", &[]).await.is_err(), "foreign keys are enforced again");
    }
    let _ = fs::remove_dir_all(&project);
    Ok(())
}

#[tokio::test]
async fn without_a_terminal_nothing_is_deleted() -> anyhow::Result<()> {
    let project = sqlite_project("refuses")?;
    let url = project.join("dev.sqlite").to_string_lossy().to_string();
    let adapter = SqliteAdapter::new(url.clone()).await.map_err(anyhow::Error::msg)?;
    adapter.execute("CREATE TABLE kept (id TEXT PRIMARY KEY)", &[]).await?;

    let output = Command::new(env!("CARGO_BIN_EXE_dinoco_cli"))
        .args(["db", "reset", "--non-interactive"])
        .env("DATABASE_URL", &url)
        .env("NO_COLOR", "1")
        .current_dir(&project)
        .output()?;
    let text = format!("{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    assert_eq!(output.status.code(), Some(2), "{text}");
    assert!(text.contains("Table `kept`"), "the plan is shown first: {text}");
    assert!(text.contains("interactive terminal"), "{text}");
    assert_eq!(CliDatabase::Sqlite(adapter).reset_contents().await?.tables, ["kept"]);

    let _ = fs::remove_dir_all(&project);
    Ok(())
}

#[tokio::test]
async fn an_empty_database_needs_no_confirmation() -> anyhow::Result<()> {
    let project = sqlite_project("empty")?;
    let url = project.join("dev.sqlite").to_string_lossy().to_string();
    let output = Command::new(env!("CARGO_BIN_EXE_dinoco_cli"))
        .args(["db", "reset", "--non-interactive"])
        .env("DATABASE_URL", &url)
        .env("NO_COLOR", "1")
        .current_dir(&project)
        .output()?;
    let text = format!("{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success(), "{text}");
    assert!(text.contains("Nothing was changed"), "{text}");
    let _ = fs::remove_dir_all(&project);
    Ok(())
}

#[test]
fn workspaces_must_be_chosen_without_a_terminal() -> anyhow::Result<()> {
    let project = sqlite_project("workspaces")?;
    dinoco_tests::write_project(
        &project.join("dinoco"),
        "database Dev {\n    database = \"sqlite\"\n    database_url = env(\"DEV_URL\")\n}\ndatabase Prod {\n    database = \"sqlite\"\n    database_url = env(\"PROD_URL\")\n}\nworkspace {\n    dev { database Dev }\n    prod { database Prod }\n}\n\nmodel Kept {\n    id String @id\n}\n",
    )?;
    let output = Command::new(env!("CARGO_BIN_EXE_dinoco_cli"))
        .args(["db", "reset", "--non-interactive"])
        .env("NO_COLOR", "1")
        .current_dir(&project)
        .output()?;
    let text = format!("{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    assert_eq!(output.status.code(), Some(2), "{text}");
    assert!(text.contains("--workspace"), "{text}");
    let _ = fs::remove_dir_all(&project);
    Ok(())
}

fn sqlite_project(label: &str) -> anyhow::Result<PathBuf> {
    let project = std::env::temp_dir().join(format!("dinoco-reset-{}", unique(label)));
    let _ = fs::remove_dir_all(&project);
    fs::create_dir_all(project.join("dinoco"))?;
    write_sqlite_schema(&project)?;
    Ok(project)
}

fn write_sqlite_schema(project: &Path) -> anyhow::Result<()> {
    dinoco_tests::write_project(
        &project.join("dinoco"),
        "database Main {\n    database = \"sqlite\"\n    database_url = env(\"DATABASE_URL\")\n}\n\nmodel Kept {\n    id String @id\n}\n",
    )?;
    Ok(())
}
