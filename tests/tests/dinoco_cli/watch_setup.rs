//! The CLI side of `@@with_watch_changes`: `migrate generate` and
//! `migrate run` create what `dinoco::watch` needs (the replication user and,
//! on PostgreSQL, one publication per watched table logging full rows) and
//! delete it once no model declares the attribute. The user they create is
//! then used to stream changes for real.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use dinoco::{DinocoClient, Entity, WatchEvent, insert_into, watch};
use dinoco_engine::mysql_async::prelude::Queryable;
use dinoco_engine::{Backend, DinocoAdapter, MySqlAdapter, PostgresAdapter};

const POSTGRES_ADMIN_URL: &str = "postgres://dinoco:dinoco@localhost:5432/dinoco";
const MYSQL_ADMIN_URL: &str = "mysql://dinoco:dinoco@localhost:3306/dinoco";
const REPLICA_USER: &str = "dinoco_watch_replica";
/// A password with a quote, which the CLI must escape.
const REPLICA_PASSWORD_URL_ENCODED: &str = "it%27s-secret";
static NEXT_TEST_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Entity)]
#[dinoco(table_name = "account", watch_changes)]
pub struct WcAccount {
    #[dinoco(primary_key)]
    pub id: String,
    pub email: String,
}

fn models(account_watched: bool, bank_watched: bool) -> String {
    let watch = |watched: bool| if watched { "\n    @@with_watch_changes" } else { "" };
    format!(
        "model Account {{\n    id    String @id\n    email String{}\n}}\n\nmodel Bank {{\n    id   String @id\n    name String{}\n}}\n",
        watch(account_watched),
        watch(bank_watched)
    )
}

fn write_schema(project: &Path, provider: &str, models: &str) {
    fs::create_dir_all(project.join("dinoco")).expect("dinoco dir");
    fs::write(
        project.join("dinoco/schema.dinoco"),
        format!(
            "config {{\n    database = \"{provider}\"\n    database_url = env(\"DATABASE_URL\")\n    replication_url = env(\"REPLICATION_DATABASE_URL\")\n}}\n\n{models}"
        ),
    )
    .expect("schema");
}

fn run_cli(project: &Path, database_url: &str, replication_url: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_dinoco_cli"))
        .args(args)
        .arg("--non-interactive")
        .env("DATABASE_URL", database_url)
        .env("REPLICATION_DATABASE_URL", replication_url)
        .env("DINOCO_CLI_CONFIRM_MIGRATION", "true")
        .env("NO_COLOR", "1")
        .current_dir(project)
        .output()
        .expect("dinoco cli")
}

fn text(output: &Output) -> String {
    format!("{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr))
}

fn assert_success(output: &Output) -> String {
    let text = text(output);
    assert!(output.status.success(), "{text}");
    text
}

fn unique(label: &str) -> String {
    format!("{label}_{}_{}", std::process::id(), NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed))
}

fn project_dir(name: &str) -> PathBuf {
    let project = std::env::temp_dir().join(format!("dinoco-watch-setup-{name}"));
    let _ = fs::remove_dir_all(&project);
    fs::create_dir_all(&project).expect("project dir");
    project
}

/// Streams one insert of `account` through a watch connected with
/// `replication_url`, proving that user can log in and replicate.
async fn assert_streams(client: DinocoClient) -> anyhow::Result<()> {
    let client = Arc::new(client);
    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    let task = tokio::spawn({
        let client = Arc::clone(&client);
        async move {
            watch::<WcAccount>()
                .on_event(move |event| {
                    sender.send(event).ok();
                })
                .observer(&client)
                .await
        }
    });

    let mut streamed = false;
    for attempt in 0..60 {
        let account = WcAccount { id: format!("probe-{attempt}"), email: "probe@dinoco.rs".to_string() };
        insert_into::<WcAccount>().value(&account).execute(&*client).await?;
        match tokio::time::timeout(Duration::from_millis(500), events.recv()).await {
            Ok(Some(WatchEvent::Created(row))) => {
                assert!(row.id.starts_with("probe-"));
                streamed = true;
                break;
            }
            Ok(other) => panic!("unexpected event {other:?}; watch result: {:?}", task.is_finished()),
            Err(_) if task.is_finished() => panic!("the watch stopped: {:?}", task.await),
            Err(_) => {}
        }
    }
    task.abort();
    assert!(streamed, "the replication user never streamed a change");
    Ok(())
}

#[tokio::test]
async fn postgres_creates_and_removes_the_watch_setup() -> anyhow::Result<()> {
    let name = unique("dinoco_watch_cli");
    let admin = PostgresAdapter::direct(POSTGRES_ADMIN_URL).await?;
    admin.execute(&format!("CREATE DATABASE {name}"), &[]).await?;
    let url = format!("postgres://dinoco:dinoco@localhost:5432/{name}");
    let replica_url = format!("postgres://{REPLICA_USER}:{REPLICA_PASSWORD_URL_ENCODED}@localhost:5432/{name}");
    let project = project_dir(&name);

    // In a task, so a failed assertion still reaches the cleanup below.
    let outcome = tokio::spawn({
        let (url, replica_url, project) = (url.clone(), replica_url.clone(), project.clone());
        async move {
            let db = PostgresAdapter::direct(&url).await?;
            let conn = db.pool.get().await?;
            let publications = || async {
                let rows = conn
                    .query(
                        "SELECT pubname || ':' || COALESCE(tablename, '') FROM pg_publication p \
                     LEFT JOIN pg_publication_tables USING (pubname) WHERE pubname LIKE 'dinoco_watch_%' ORDER BY 1",
                        &[],
                    )
                    .await?;
                anyhow::Ok(rows.iter().map(|row| row.get::<_, String>(0)).collect::<Vec<_>>())
            };
            let identity = |table: &'static str| {
                let conn = &conn;
                async move {
                    let row =
                        conn.query_one("SELECT relreplident::text FROM pg_class WHERE relname = $1", &[&table]).await?;
                    anyhow::Ok(row.get::<_, String>(0))
                }
            };
            let role = || async {
                let row = conn
                    .query_opt(
                        "SELECT rolreplication, rolcanlogin, shobj_description(oid, 'pg_authid'), \
                     has_table_privilege(rolname, 'public.account', 'SELECT') FROM pg_roles WHERE rolname = $1",
                        &[&REPLICA_USER],
                    )
                    .await?;
                anyhow::Ok(row.map(|row| {
                    (
                        row.get::<_, bool>(0),
                        row.get::<_, bool>(1),
                        row.get::<_, Option<String>>(2),
                        row.get::<_, bool>(3),
                    )
                }))
            };

            // Adding the attribute creates everything.
            write_schema(&project, "postgresql", &models(true, false));
            let output = assert_success(&run_cli(&project, &url, &replica_url, &["migrate", "generate", "--yes"]));
            assert!(output.contains("Watch `account` (publication dinoco_watch_account)"), "{output}");
            assert!(output.contains(&format!("Create the replication user `{REPLICA_USER}`")), "{output}");
            assert!(!output.contains("it's-secret"), "the password must never be printed: {output}");
            assert_eq!(publications().await?, ["dinoco_watch_account:account"]);
            assert_eq!(identity("account").await?, "f");
            assert_eq!(identity("bank").await?, "d");
            assert_eq!(role().await?, Some((true, true, Some("dinoco replication user".to_string()), true)));

            // The user it created streams changes.
            let client = DinocoClient::new(Backend::Postgres(PostgresAdapter::direct(&url).await?))
                .with_replication_url(replica_url.clone());
            assert_streams(client).await?;

            // Nothing changed: nothing to report.
            let output = assert_success(&run_cli(&project, &url, &replica_url, &["migrate", "generate", "--yes"]));
            assert!(!output.contains("Watch `"), "{output}");

            // `migrate run` repairs a setup changed by hand.
            conn.batch_execute("DROP PUBLICATION dinoco_watch_account; ALTER TABLE account REPLICA IDENTITY DEFAULT")
                .await?;
            let output = assert_success(&run_cli(&project, &url, &replica_url, &["migrate", "run"]));
            assert!(output.contains("Watch `account`"), "{output}");
            assert!(output.contains("Log full rows of `account`"), "{output}");
            assert_eq!(publications().await?, ["dinoco_watch_account:account"]);
            assert_eq!(identity("account").await?, "f");

            // Moving the attribute moves the setup.
            write_schema(&project, "postgresql", &models(false, true));
            let output = assert_success(&run_cli(&project, &url, &replica_url, &["migrate", "generate", "--yes"]));
            assert!(output.contains("Stop watching `account`"), "{output}");
            assert!(output.contains("Watch `bank`"), "{output}");
            assert_eq!(publications().await?, ["dinoco_watch_bank:bank"]);
            assert_eq!(identity("account").await?, "d");
            assert_eq!(identity("bank").await?, "f");
            assert!(role().await?.is_some());

            // Removing it from every model removes the replication user too.
            write_schema(&project, "postgresql", &models(false, false));
            let output = assert_success(&run_cli(&project, &url, &replica_url, &["migrate", "generate", "--yes"]));
            assert!(output.contains("Stop watching `bank`"), "{output}");
            assert!(output.contains(&format!("Remove the replication user `{REPLICA_USER}`")), "{output}");
            assert!(publications().await?.is_empty());
            assert_eq!(identity("bank").await?, "d");
            assert_eq!(role().await?, None);
            anyhow::Ok(())
        }
    })
    .await;

    let _ = fs::remove_dir_all(&project);
    admin.execute(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"), &[]).await?;
    admin.execute(&format!("DROP ROLE IF EXISTS {REPLICA_USER}"), &[]).await?;
    outcome?
}

#[tokio::test]
async fn postgres_reports_a_missing_replication_url_variable() -> anyhow::Result<()> {
    let name = unique("dinoco_watch_cli_env");
    let admin = PostgresAdapter::direct(POSTGRES_ADMIN_URL).await?;
    admin.execute(&format!("CREATE DATABASE {name}"), &[]).await?;
    let url = format!("postgres://dinoco:dinoco@localhost:5432/{name}");
    let project = project_dir(&name);

    write_schema(&project, "postgresql", &models(true, false));
    let output = Command::new(env!("CARGO_BIN_EXE_dinoco_cli"))
        .args(["migrate", "generate", "--yes", "--non-interactive"])
        .env("DATABASE_URL", &url)
        .env_remove("REPLICATION_DATABASE_URL")
        .env("NO_COLOR", "1")
        .current_dir(&project)
        .output()?;
    let output_text = text(&output);

    let _ = fs::remove_dir_all(&project);
    admin.execute(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"), &[]).await?;
    assert!(!output.status.success(), "{output_text}");
    assert!(output_text.contains("REPLICATION_DATABASE_URL` is not set"), "{output_text}");
    Ok(())
}

#[tokio::test]
async fn mysql_creates_and_removes_the_replication_user() -> anyhow::Result<()> {
    let name = unique("dinoco_watch_cli");
    let admin = MySqlAdapter::new(MYSQL_ADMIN_URL);
    admin.execute(&format!("CREATE DATABASE {name}"), &[]).await?;
    let url = format!("mysql://dinoco:dinoco@localhost:3306/{name}");
    let replica_url = format!("mysql://{REPLICA_USER}:{REPLICA_PASSWORD_URL_ENCODED}@localhost:3306/{name}");
    let project = project_dir(&name);

    let outcome = tokio::spawn({
        let (admin, url, replica_url, project, name) =
            (admin.clone(), url.clone(), replica_url.clone(), project.clone(), name.clone());
        async move {
            let mut conn = admin.pool.get_conn().await?;
            write_schema(&project, "mysql", &models(true, false));
            let output = assert_success(&run_cli(&project, &url, &replica_url, &["migrate", "generate", "--yes"]));
            assert!(output.contains(&format!("Create the replication user `{REPLICA_USER}`")), "{output}");
            assert!(output.contains("Watch `account`"), "{output}");
            assert_eq!(mysql_user_comment(&mut conn).await?.as_deref(), Some("dinoco replication user"));
            // Another account's grants need SELECT on the `mysql` schema; the
            // replication user reads its own.
            let grants = replica_grants(&replica_url).await?;
            assert!(grants.contains("REPLICATION SLAVE, REPLICATION CLIENT"), "{grants}");
            assert!(grants.contains(&format!("GRANT SELECT ON `{name}`.`account`")), "{grants}");

            let client =
                DinocoClient::new(Backend::Mysql(MySqlAdapter::new(&url))).with_replication_url(replica_url.clone());
            assert_streams(client).await?;

            write_schema(&project, "mysql", &models(false, true));
            let output = assert_success(&run_cli(&project, &url, &replica_url, &["migrate", "generate", "--yes"]));
            assert!(output.contains("Stop watching `account`"), "{output}");
            assert!(output.contains("Watch `bank`"), "{output}");

            write_schema(&project, "mysql", &models(false, false));
            let output = assert_success(&run_cli(&project, &url, &replica_url, &["migrate", "generate", "--yes"]));
            assert!(output.contains(&format!("Remove the replication user `{REPLICA_USER}`")), "{output}");
            assert_eq!(mysql_user_comment(&mut conn).await?, None);
            anyhow::Ok(())
        }
    })
    .await;

    let _ = fs::remove_dir_all(&project);
    admin.execute(&format!("DROP DATABASE IF EXISTS {name}"), &[]).await?;
    admin.execute(&format!("DROP USER IF EXISTS '{REPLICA_USER}'@'%'"), &[]).await.ok();
    outcome?
}

/// The comment of the MySQL replication user, `None` when it does not exist.
async fn mysql_user_comment(conn: &mut dinoco_engine::mysql_async::Conn) -> anyhow::Result<Option<String>> {
    let comment: Option<Option<String>> = conn
        .exec_first(
            "SELECT JSON_UNQUOTE(JSON_EXTRACT(ATTRIBUTE, '$.comment')) FROM information_schema.USER_ATTRIBUTES \
             WHERE USER = ? AND HOST = '%'",
            (REPLICA_USER,),
        )
        .await?;
    Ok(comment.flatten())
}

/// `SHOW GRANTS` of the replication user, connected as that user.
async fn replica_grants(replica_url: &str) -> anyhow::Result<String> {
    let mut conn = MySqlAdapter::new(replica_url).pool.get_conn().await?;
    let grants: Vec<String> = conn.query("SHOW GRANTS").await?;
    Ok(grants.join("\n"))
}
