//! A client with several databases: each query runs on its model's
//! database, a model several databases declare is read from each in turn,
//! a transaction across databases commits in two phases, and a database
//! that can't be reached moves to its fallback.

use std::time::Duration;

use dinoco::{
    Backend, Connect, DatabaseClient, DatabaseError, DatabaseSpec, DinocoAdapter, DinocoClient, Entity, MySqlAdapter,
    PendingCommit, SqliteAdapter, TestAmbient, TransactionError, count, delete_many, find_first, find_many,
    insert_into, transaction, transaction_with_error, update,
};

#[derive(Debug, Clone, PartialEq, Entity)]
#[dinoco(table_name = "user")]
#[dinoco(database = "Main")]
pub struct User {
    #[dinoco(primary_key)]
    id: i64,
    name: String,
}

#[derive(Debug, Clone, PartialEq, Entity)]
#[dinoco(table_name = "invoice")]
#[dinoco(database = "Billing")]
pub struct Invoice {
    #[dinoco(primary_key)]
    id: i64,
    total: i64,
}

/// Declared by both databases, as `dinoco/models/shared/` generates it.
#[derive(Debug, Clone, PartialEq, Entity)]
#[dinoco(table_name = "country")]
#[dinoco(database = "Main")]
#[dinoco(database = "Billing")]
pub struct Country {
    #[dinoco(primary_key)]
    code: String,
    name: String,
}

/// Generated before v3: it names no database.
#[derive(Debug, Clone, PartialEq, Entity)]
#[dinoco(table_name = "user")]
pub struct Unrouted {
    #[dinoco(primary_key)]
    id: i64,
    name: String,
}

/// Lives in a database these clients don't connect to.
#[derive(Debug, Clone, PartialEq, Entity)]
#[dinoco(table_name = "log")]
#[dinoco(database = "Archive")]
pub struct Log {
    #[dinoco(primary_key)]
    id: i64,
}

const MAIN_TABLES: &[&str] = &[
    "CREATE TABLE \"user\" (\"id\" INTEGER PRIMARY KEY, \"name\" TEXT NOT NULL)",
    "CREATE TABLE \"country\" (\"code\" TEXT PRIMARY KEY, \"name\" TEXT NOT NULL)",
];
const BILLING_TABLES: &[&str] = &[
    "CREATE TABLE \"invoice\" (\"id\" INTEGER PRIMARY KEY, \"total\" INTEGER NOT NULL)",
    "CREATE TABLE \"country\" (\"code\" TEXT PRIMARY KEY, \"name\" TEXT NOT NULL)",
];

async fn sqlite(tables: &[&str]) -> anyhow::Result<Backend> {
    let adapter = SqliteAdapter::memory().await?;
    for table in tables {
        adapter.execute(table, &[]).await?;
    }
    Ok(Backend::Sqlite(adapter))
}

/// A MySQL server nobody listens for: every query fails to connect.
fn unreachable() -> Backend {
    Backend::Mysql(MySqlAdapter::new("mysql://dinoco:dinoco@127.0.0.1:1/dinoco"))
}

/// `Main` and `Billing`, each an in-memory SQLite database.
async fn client() -> anyhow::Result<DinocoClient> {
    Ok(DinocoClient::from_databases(vec![
        DatabaseClient::new("Main", sqlite(MAIN_TABLES).await?),
        DatabaseClient::new("Billing", sqlite(BILLING_TABLES).await?),
    ]))
}

fn user(id: i64) -> User {
    User { id, name: format!("user {id}") }
}

fn invoice(id: i64) -> Invoice {
    Invoice { id, total: id * 100 }
}

/// Rows of `user` in Main and of `invoice` in Billing.
async fn state(client: &DinocoClient) -> anyhow::Result<(i64, i64)> {
    Ok((count::<User>().execute(client).await?.total, count::<Invoice>().execute(client).await?.total))
}

async fn raw_count(backend: &Backend, table: &str) -> anyhow::Result<i64> {
    let Backend::Sqlite(adapter) = backend else { unreachable!("sqlite test") };
    adapter.query_count(&format!("SELECT COUNT(*) FROM \"{table}\""), &[]).await
}

// ---------------------------------------------------------------------------
// Routing
// ---------------------------------------------------------------------------

#[tokio::test]
async fn each_model_runs_on_its_own_database() -> anyhow::Result<()> {
    let client = client().await?;

    insert_into::<User>().values(user(1)).execute(&client).await?;
    insert_into::<Invoice>().values(invoice(1)).execute(&client).await?;
    update::<User>().where_(|x| x.id.eq(1)).update(|x| x.name.set("ada")).execute(&client).await?;

    let [main, billing] = client.databases() else { unreachable!("two databases") };
    assert_eq!(raw_count(main.backend(), "user").await?, 1);
    assert_eq!(raw_count(billing.backend(), "invoice").await?, 1);
    assert_eq!(find_first::<User>().execute(&client).await?, Some(User { id: 1, name: "ada".into() }));
    assert_eq!(find_many::<Invoice>().execute(&client).await?, [invoice(1)]);

    delete_many::<Invoice>().execute(&client).await?;
    assert_eq!(state(&client).await?, (1, 0));
    Ok(())
}

#[tokio::test]
async fn a_shared_model_is_written_to_its_first_database_and_read_from_each() -> anyhow::Result<()> {
    let client = client().await?;
    let [main, billing] = client.databases() else { unreachable!("two databases") };

    insert_into::<Country>().values(Country { code: "BR".into(), name: "Brasil".into() }).execute(&client).await?;
    assert_eq!(raw_count(main.backend(), "country").await?, 1, "writes run on the first database");
    assert_eq!(raw_count(billing.backend(), "country").await?, 0);

    // A row only Billing holds is found there once Main has none.
    let Backend::Sqlite(adapter) = billing.backend() else { unreachable!("sqlite test") };
    adapter.execute("INSERT INTO \"country\" (\"code\", \"name\") VALUES ('PT', 'Portugal')", &[]).await?;
    let portugal = find_first::<Country>().where_(|x| x.code.eq("PT")).execute(&client).await?;
    assert_eq!(portugal.map(|country| country.name), Some("Portugal".to_string()));

    // Main answers first when it has rows.
    let all = find_many::<Country>().execute(&client).await?;
    assert_eq!(all.iter().map(|country| country.code.as_str()).collect::<Vec<_>>(), ["BR"]);

    // Nowhere: the empty answer.
    assert!(find_first::<Country>().where_(|x| x.code.eq("JP")).execute(&client).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn a_model_must_name_a_database_the_client_connects_to() -> anyhow::Result<()> {
    let client = client().await?;

    let error = find_many::<Unrouted>().execute(&client).await.expect_err("names no database");
    let message = format!("{error:#}");
    assert!(message.contains("`Unrouted` names no database"), "{message}");
    assert!(message.contains("`Main`, `Billing`"), "{message}");

    let error = find_many::<Log>().execute(&client).await.expect_err("unknown database");
    let message = format!("{error:#}");
    assert!(message.contains("`Log` lives in database `Archive`"), "{message}");

    // A client of one database runs every model there, named or not.
    let single = DinocoClient::from_databases(vec![DatabaseClient::new("Main", sqlite(MAIN_TABLES).await?)]);
    insert_into::<Unrouted>().values(Unrouted { id: 7, name: "legacy".into() }).execute(&single).await?;
    assert_eq!(count::<User>().execute(&single).await?.total, 1);
    Ok(())
}

// ---------------------------------------------------------------------------
// Transactions across databases
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_transaction_across_databases_commits_both() -> anyhow::Result<()> {
    let client = client().await?;

    let seen = transaction(&client, |tx| async move {
        insert_into::<User>().values(user(1)).execute(&tx).await?;
        insert_into::<Invoice>().values(invoice(1)).execute(&tx).await?;
        let users = count::<User>().execute(&tx).await?.total;
        let invoices = count::<Invoice>().execute(&tx).await?.total;
        Ok((users, invoices))
    })
    .await?;

    assert_eq!(seen, (1, 1), "the closure reads its own writes on both databases");
    assert_eq!(state(&client).await?, (1, 1));
    Ok(())
}

#[tokio::test]
async fn an_error_rolls_back_every_database() -> anyhow::Result<()> {
    let client = client().await?;

    let result = transaction(&client, |tx| async move {
        insert_into::<User>().values(user(1)).execute(&tx).await?;
        insert_into::<Invoice>().values(invoice(1)).execute(&tx).await?;
        anyhow::bail!("stop");
        #[allow(unreachable_code)]
        Ok(())
    })
    .await;

    assert!(result.is_err());
    assert_eq!(state(&client).await?, (0, 0));
    Ok(())
}

#[derive(Debug, PartialEq)]
struct Refused;

impl std::fmt::Display for Refused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("refused")
    }
}

#[tokio::test]
async fn a_custom_error_rolls_back_every_database() -> anyhow::Result<()> {
    let client = client().await?;

    let result = transaction_with_error::<Refused, ()>(&client, async |tx| {
        insert_into::<Invoice>().values(invoice(1)).execute(&tx).await?;
        insert_into::<User>().values(user(1)).execute(&tx).await?;
        Err(TransactionError::Custom(Refused))
    })
    .await;

    assert!(matches!(result, Err(TransactionError::Custom(Refused))), "{result:?}");
    assert_eq!(state(&client).await?, (0, 0));
    Ok(())
}

#[tokio::test]
async fn a_failure_on_the_second_database_rolls_back_the_first() -> anyhow::Result<()> {
    let client = client().await?;
    insert_into::<Invoice>().values(invoice(1)).execute(&client).await?;

    let result = transaction(&client, |tx| async move {
        insert_into::<User>().values(user(1)).execute(&tx).await?;
        insert_into::<Invoice>().values(invoice(1)).execute(&tx).await?;
        Ok(())
    })
    .await;

    assert!(matches!(result, Err(TransactionError::Create(_))), "{result:?}");
    assert_eq!(state(&client).await?, (0, 1));
    Ok(())
}

#[tokio::test]
async fn a_transaction_on_one_database_leaves_the_other_alone() -> anyhow::Result<()> {
    let client = client().await?;

    transaction(&client, |tx| async move {
        insert_into::<Invoice>().values(invoice(1)).execute(&tx).await?;
        Ok(())
    })
    .await?;
    assert_eq!(state(&client).await?, (0, 1));

    // No query at all: nothing begins anywhere.
    transaction(&client, |_tx| async move { Ok(()) }).await?;
    assert_eq!(state(&client).await?, (0, 1));
    Ok(())
}

#[tokio::test]
async fn concurrent_queries_on_two_databases_share_the_transaction() -> anyhow::Result<()> {
    let client = client().await?;

    transaction(&client, |tx| async move {
        let (users, invoices) = tokio::join!(
            insert_into::<User>().values(user(1)).execute(&tx),
            insert_into::<Invoice>().values(invoice(1)).execute(&tx),
        );
        users?;
        invoices?;
        Ok(())
    })
    .await?;

    assert_eq!(state(&client).await?, (1, 1));
    Ok(())
}

#[tokio::test]
async fn a_cancelled_transaction_keeps_nothing() -> anyhow::Result<()> {
    let client = client().await?;

    let timed_out = tokio::time::timeout(
        Duration::from_millis(200),
        transaction(&client, |tx| async move {
            insert_into::<User>().values(user(1)).execute(&tx).await?;
            insert_into::<Invoice>().values(invoice(1)).execute(&tx).await?;
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok(())
        }),
    )
    .await;
    assert!(timed_out.is_err(), "the transaction was still running");

    // The dropped parts roll back in the background.
    let mut state_now = state(&client).await?;
    for _ in 0..20 {
        if state_now == (0, 0) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        state_now = state(&client).await?;
    }
    assert_eq!(state_now, (0, 0));
    Ok(())
}

#[tokio::test]
async fn a_transaction_needs_routed_models() -> anyhow::Result<()> {
    let client = client().await?;

    let result = transaction(&client, |tx| async move {
        insert_into::<User>().values(user(1)).execute(&tx).await?;
        find_many::<Unrouted>().execute(&tx).await?;
        Ok(())
    })
    .await;

    let message = result.expect_err("an unrouted model").to_string();
    assert!(message.contains("names no database, and this transaction spans several"), "{message}");
    assert_eq!(state(&client).await?, (0, 0), "the write before it rolled back");
    Ok(())
}

#[tokio::test]
async fn a_database_that_cant_begin_fails_the_transaction_and_rolls_back_the_others() -> anyhow::Result<()> {
    let client = DinocoClient::from_databases(vec![
        DatabaseClient::new("Main", sqlite(MAIN_TABLES).await?),
        DatabaseClient::new("Billing", unreachable()),
    ]);

    let result = transaction(&client, |tx| async move {
        insert_into::<User>().values(user(1)).execute(&tx).await?;
        insert_into::<Invoice>().values(invoice(1)).execute(&tx).await?;
        Ok(())
    })
    .await;

    let Err(TransactionError::Begin(error)) = result else { panic!("BEGIN failed: {result:?}") };
    assert!(dinoco::is_connection_error(error.original()), "{error:#}");
    assert_eq!(count::<User>().execute(&client).await?.total, 0);
    Ok(())
}

#[test]
fn transaction_errors_across_databases_name_the_databases() {
    let error = || DatabaseError::new(anyhow::anyhow!("connection lost"));

    let prepare = TransactionError::<std::convert::Infallible>::Prepare(error());
    assert_eq!(prepare.to_string(), "failed to prepare transaction, rolled back: connection lost");

    let partial = TransactionError::<std::convert::Infallible>::PartialCommit {
        committed: vec!["Main".into()],
        pending: vec![
            PendingCommit { database: "Billing".into(), prepared_id: Some("dinoco-1-1".into()) },
            PendingCommit { database: "Cache".into(), prepared_id: None },
        ],
        source: error(),
    };
    assert_eq!(partial.to_string(), "transaction committed on `Main` but not on `Billing`, `Cache`: connection lost");

    let nothing = TransactionError::<std::convert::Infallible>::PartialCommit {
        committed: Vec::new(),
        pending: vec![PendingCommit { database: "Billing".into(), prepared_id: Some("dinoco-1-1".into()) }],
        source: error(),
    };
    assert_eq!(nothing.to_string(), "transaction prepared but not committed on `Billing`: connection lost");
    assert!(std::error::Error::source(&nothing).is_some());
}

// ---------------------------------------------------------------------------
// Fallback
// ---------------------------------------------------------------------------

/// Main can't be reached; its fallback holds one user.
async fn client_with_a_fallback() -> anyhow::Result<DinocoClient> {
    let fallback = DatabaseClient::new("MainFallback", sqlite(MAIN_TABLES).await?);
    let Backend::Sqlite(adapter) = fallback.backend() else { unreachable!("sqlite test") };
    adapter.execute("INSERT INTO \"user\" (\"id\", \"name\") VALUES (1, 'standby')", &[]).await?;
    Ok(DinocoClient::from_databases(vec![
        DatabaseClient::new("Main", unreachable()).with_fallback(fallback),
        DatabaseClient::new("Billing", sqlite(BILLING_TABLES).await?),
    ]))
}

#[tokio::test]
async fn queries_move_to_the_fallback_only_when_asked() -> anyhow::Result<()> {
    let client = client_with_a_fallback().await?;

    let error = find_many::<User>().execute(&client).await.expect_err("Main is down");
    assert!(dinoco::is_connection_error(&error), "{error:#}");

    let users = find_many::<User>().with_fallback().execute(&client).await?;
    assert_eq!(users, [User { id: 1, name: "standby".into() }]);

    // Billing has no fallback and is up: nothing changes there.
    insert_into::<Invoice>().values(invoice(1)).with_fallback().execute(&client).await?;
    assert_eq!(count::<Invoice>().execute(&client).await?.total, 1);
    Ok(())
}

#[tokio::test]
async fn automatic_fallback_moves_every_query_until_disabled() -> anyhow::Result<()> {
    let client = client_with_a_fallback().await?;
    assert!(!client.is_fallback_automatic());

    client.enable_fallback_automatic();
    assert!(client.is_fallback_automatic());
    insert_into::<User>().values(user(2)).execute(&client).await?;
    assert_eq!(count::<User>().execute(&client).await?.total, 2);

    // A transaction begins on the fallback too.
    transaction(&client, |tx| async move {
        insert_into::<User>().values(user(3)).execute(&tx).await?;
        Ok(())
    })
    .await?;
    assert_eq!(count::<User>().execute(&client).await?.total, 3);

    client.disable_fallback_automatic();
    assert!(find_many::<User>().execute(&client).await.is_err(), "back to the primary");
    Ok(())
}

#[tokio::test]
async fn errors_of_the_query_itself_never_move_to_the_fallback() -> anyhow::Result<()> {
    let fallback = DatabaseClient::new("MainFallback", sqlite(MAIN_TABLES).await?);
    let client = DinocoClient::from_databases(vec![
        DatabaseClient::new("Main", sqlite(MAIN_TABLES).await?).with_fallback(fallback),
        DatabaseClient::new("Billing", sqlite(BILLING_TABLES).await?),
    ]);
    client.enable_fallback_automatic();

    insert_into::<User>().values(user(1)).execute(&client).await?;
    let duplicate = insert_into::<User>().values(user(1)).execute(&client).await;
    assert!(duplicate.is_err(), "a unique violation stays an error");

    let [main, _] = client.databases() else { unreachable!("two databases") };
    let fallback = main.fallback().expect("fallback");
    assert_eq!(raw_count(main.backend(), "user").await?, 1);
    assert_eq!(raw_count(fallback.backend(), "user").await?, 0, "the fallback never saw the writes");
    Ok(())
}

// ---------------------------------------------------------------------------
// connect(): what the generated `dinoco::connect()` builds
// ---------------------------------------------------------------------------

static CONNECT_FALLBACK: DatabaseSpec = DatabaseSpec {
    name: "MainFallback",
    kind: "sqlite",
    connection: "direct",
    database_url: "DINOCO_CONNECT_TEST_FALLBACK_URL",
    replication_url: None,
    read_replicas: &[],
    fallback: None,
};

static CONNECT_DATABASES: [DatabaseSpec; 2] = [
    DatabaseSpec {
        name: "Main",
        kind: "sqlite",
        connection: "direct",
        database_url: "DINOCO_CONNECT_TEST_MAIN_URL",
        replication_url: Some("DINOCO_CONNECT_TEST_REPLICATION_URL"),
        read_replicas: &["DINOCO_CONNECT_TEST_REPLICA_URL"],
        fallback: Some(&CONNECT_FALLBACK),
    },
    DatabaseSpec {
        name: "Billing",
        kind: "sqlite",
        connection: "direct",
        database_url: "DINOCO_CONNECT_TEST_BILLING_URL",
        replication_url: None,
        read_replicas: &[],
        fallback: None,
    },
];

static UNSET_DATABASES: [DatabaseSpec; 1] = [DatabaseSpec {
    name: "Main",
    kind: "sqlite",
    connection: "direct",
    database_url: "DINOCO_CONNECT_TEST_NEVER_SET_URL",
    replication_url: None,
    read_replicas: &[],
    fallback: None,
}];

/// Points every variable of `CONNECT_DATABASES` at a file of `dir`. Every
/// test sets the same values, so running them in parallel is harmless.
fn set_connect_variables(dir: &std::path::Path) {
    for (variable, file) in [
        ("DINOCO_CONNECT_TEST_MAIN_URL", "main.db"),
        ("DINOCO_CONNECT_TEST_REPLICA_URL", "main.db"),
        ("DINOCO_CONNECT_TEST_FALLBACK_URL", "fallback.db"),
        ("DINOCO_CONNECT_TEST_BILLING_URL", "billing.db"),
        ("DINOCO_CONNECT_TEST_REPLICATION_URL", "replication.db"),
    ] {
        // SAFETY: only these tests read these variables, and they all write
        // the same values.
        unsafe { std::env::set_var(variable, dir.join(file)) };
    }
}

fn connect_dir() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("dinoco-connect-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("connect test folder");
    dir
}

#[tokio::test]
async fn connect_builds_every_database_with_its_fallback_and_replicas() -> anyhow::Result<()> {
    let dir = connect_dir();
    set_connect_variables(&dir);

    let client = Connect::new(&CONNECT_DATABASES).with_logger(true).await?;

    let names = client.databases().iter().map(DatabaseClient::name).collect::<Vec<_>>();
    assert_eq!(names, ["Main", "Billing"]);
    let [main, billing] = client.databases() else { unreachable!("two databases") };
    assert_eq!(main.fallback().map(DatabaseClient::name), Some("MainFallback"));
    assert_eq!(main.read_replicas().len(), 1);
    assert_eq!(main.replication_url(), Some(dir.join("replication.db").to_str().expect("utf-8 path")));
    assert!(billing.fallback().is_none() && billing.read_replicas().is_empty());
    assert!(main.backend().logger_enabled() && billing.backend().logger_enabled());
    assert!(main.fallback().expect("fallback").backend().logger_enabled(), "the logger reaches the fallback");
    Ok(())
}

#[tokio::test]
async fn connect_names_the_variable_that_is_not_set() {
    let Err(error) = Connect::new(&UNSET_DATABASES).await else { panic!("the variable is not set") };
    assert_eq!(
        error.to_string(),
        "the environment variable `DINOCO_CONNECT_TEST_NEVER_SET_URL` (the database_url of database `Main`) is not set"
    );
}

#[tokio::test]
async fn connect_sizes_only_the_pools_dinoco_owns() -> anyhow::Result<()> {
    set_connect_variables(&connect_dir());

    let Err(error) = Connect::new(&CONNECT_DATABASES).database("Billing", |pool| pool.max_connections(50)).await else {
        panic!("SQLite has no pool sizes");
    };
    let message = error.to_string();
    assert!(message.contains("database `Billing` connects to sqlite"), "{message}");

    let Err(error) = Connect::new(&CONNECT_DATABASES).database("Missing", |pool| pool).await else {
        panic!("no such database");
    };
    assert!(error.to_string().contains("the workspace has no database `Missing` (it has `Main`, `Billing`)"));

    // Naming a database without sizes is fine anywhere; the sizes for every
    // database only reach PostgreSQL direct pools.
    let client =
        Connect::new(&CONNECT_DATABASES).max_connections(4).min_connections(1).database("Billing", |pool| pool).await?;
    assert_eq!(client.databases().len(), 2);
    Ok(())
}

#[tokio::test]
async fn connect_in_tests_builds_the_test_ambient() -> anyhow::Result<()> {
    let schema = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/test_ambient/schema.dinoco");

    let client =
        Connect::new(&UNSET_DATABASES).test_ambient(TestAmbient::new().schema(schema)).with_logger(true).await?;

    assert_eq!(client.databases()[0].name(), "Main");
    assert!(client.databases()[0].backend().logger_enabled());
    let Backend::Sqlite(adapter) = client.databases()[0].backend() else { unreachable!("the test ambient is SQLite") };
    assert_eq!(adapter.query_count("SELECT COUNT(*) FROM sqlite_master WHERE name = 'account'", &[]).await?, 1);
    Ok(())
}
