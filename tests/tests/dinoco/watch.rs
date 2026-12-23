//! `dinoco::watch`: change data capture from the PostgreSQL WAL (logical
//! replication) and the MySQL binlog.
//!
//! Each scenario creates its watched table, starts a watch in a task and
//! waits until it streams (a probe row must come through), then writes with
//! Dinoco's builders, transactions and plain SQL: every writer is seen, since
//! changes are read from the database log. Covers every event, the decoded
//! types (enum, JSON, timestamps, NULL), the filter (rows matching before or
//! after an update), multi-row statements, transactions and rollbacks, async
//! handlers, handler errors, unset-up tables and SQLite.
//!
//! PostgreSQL needs `wal_level = logical` and a test role with REPLICATION;
//! MySQL needs `binlog_format = ROW`, `binlog_row_image = FULL` and a test
//! user with REPLICATION SLAVE and REPLICATION CLIENT.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use dinoco::DinocoClient;
use dinoco::chrono::{DateTime, TimeZone, Utc};
use dinoco::{
    DinocoEnum, Entity, TestAmbient, WatchError, WatchEvent, delete, delete_many, insert_into, insert_many,
    transaction, update, update_many, watch,
};
use dinoco_engine::{
    Backend, CreateEnumMigration, DinocoAdapter, DinocoSqlCompiler, DropEnumMigration, MigrationColumnType,
    MySqlAdapter, PostgresAdapter,
};
use dinoco_tests::{column, create_table, drop_table, nullable, primary};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::task::JoinHandle;

const POSTGRES_URL: &str = "postgres://dinoco:dinoco@localhost:5432/dinoco";
const MYSQL_URL: &str = "mysql://dinoco:dinoco@localhost:3306/dinoco";
static POSTGRES_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static MYSQL_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const TABLE: &str = "wt_account";
const PROBE: &str = "probe";
const MARKER: &str = "marker";
const EVENT_TIMEOUT: Duration = Duration::from_secs(20);

macro_rules! on_postgres_and_mysql {
    ($($scenario:ident),* $(,)?) => {
        $(
            mod $scenario {
                #[tokio::test]
                async fn postgres() -> anyhow::Result<()> {
                    super::run_on_postgres(super::$scenario).await
                }

                #[tokio::test]
                async fn mysql() -> anyhow::Result<()> {
                    super::run_on_mysql(super::$scenario).await
                }
            }
        )*
    };
}

on_postgres_and_mysql!(
    streams_every_change_with_full_rows,
    sees_changes_made_with_plain_sql,
    filter_delivers_updates_matching_before_or_after,
    multi_row_statements_arrive_row_by_row,
    transactions_arrive_on_commit_and_rollbacks_never,
    async_handlers_run_in_commit_order,
    handler_errors_stop_the_watch,
    tables_that_are_not_set_up_are_reported,
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, DinocoEnum)]
pub enum WtStatus {
    #[default]
    #[dinoco(value = "Active")]
    Active,
    #[dinoco(value = "Blocked")]
    Blocked,
}

/// Marked the way codegen writes a `@@with_watch_changes` model: its own
/// attribute next to the table name.
#[derive(Debug, Clone, PartialEq, Entity)]
#[dinoco(table_name = "wt_account")]
#[dinoco(watch_changes)]
pub struct WtAccount {
    #[dinoco(primary_key)]
    pub id: String,
    pub email: String,
    pub active: bool,
    pub balance: f64,
    pub visits: i64,
    pub status: WtStatus,
    pub bio: Option<String>,
    pub profile: Option<dinoco::serde_json::Value>,
    pub joined_at: DateTime<Utc>,
    pub closed_at: Option<DateTime<Utc>>,
}

fn account(id: &str, active: bool) -> WtAccount {
    WtAccount {
        id: id.to_string(),
        email: format!("{id}@dinoco.rs"),
        active,
        balance: 10.5,
        visits: 3,
        status: WtStatus::Active,
        bio: None,
        profile: Some(dinoco::serde_json::json!({ "plan": "pro", "seats": [1, 2] })),
        joined_at: Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).single().expect("valid timestamp"),
        closed_at: None,
    }
}

/// A running watch whose handler forwards every event.
struct Watcher {
    events: UnboundedReceiver<WatchEvent<WtAccount>>,
    task: JoinHandle<Result<(), WatchError>>,
}

impl Watcher {
    async fn start<F>(client: &Arc<DinocoClient>, filter: F) -> anyhow::Result<Self>
    where
        F: FnMut(&WtAccount) -> bool + Send + 'static,
    {
        let (sender, events) = unbounded_channel();
        let client = Arc::clone(client);
        let task = tokio::spawn(async move {
            watch::<WtAccount>()
                .filter(filter)
                .on_event(move |event| {
                    sender.send(event).ok();
                })
                .observer(&client)
                .await
        });
        Ok(Self { events, task })
    }

    /// Inserts probe rows until the watch reports one, then deletes them and
    /// drains every change up to a marker's round trip: from then on every
    /// change is streamed, in commit order.
    async fn wait_until_streaming(&mut self, client: &DinocoClient) -> anyhow::Result<()> {
        let mut streaming = false;
        for attempt in 0..60 {
            let probe = account(&format!("{PROBE}-{attempt}"), true);
            insert_into::<WtAccount>().value(&probe).execute(client).await?;
            match tokio::time::timeout(Duration::from_millis(500), self.events.recv()).await {
                Ok(Some(_)) => {
                    streaming = true;
                    break;
                }
                Ok(None) => anyhow::bail!("the watch stopped: {:?}", (&mut self.task).await),
                Err(_) if self.task.is_finished() => anyhow::bail!("the watch stopped: {:?}", (&mut self.task).await),
                Err(_) => {}
            }
        }
        anyhow::ensure!(streaming, "the watch never started streaming");

        delete_many::<WtAccount>().where_(|account| account.id.starts_with(PROBE)).execute(client).await?;
        insert_into::<WtAccount>().value(&account(MARKER, true)).execute(client).await?;
        while !matches!(self.next().await?, WatchEvent::Created(row) if row.id == MARKER) {}
        delete::<WtAccount>().where_(|account| account.id.eq(MARKER)).execute(client).await?;
        while !matches!(self.next().await?, WatchEvent::Deleted(row) if row.id == MARKER) {}
        Ok(())
    }

    async fn next(&mut self) -> anyhow::Result<WatchEvent<WtAccount>> {
        match tokio::time::timeout(EVENT_TIMEOUT, self.events.recv()).await {
            Ok(Some(event)) => Ok(event),
            Ok(None) => anyhow::bail!("the watch stopped: {:?}", (&mut self.task).await),
            Err(_) => anyhow::bail!("no change arrived within {EVENT_TIMEOUT:?}"),
        }
    }

    /// Proves no other change arrived: a marker row, committed last, must be
    /// the next event.
    async fn expect_nothing_more(&mut self, client: &DinocoClient) -> anyhow::Result<()> {
        insert_into::<WtAccount>().value(&account(MARKER, true)).execute(client).await?;
        match self.next().await? {
            WatchEvent::Created(row) if row.id == MARKER => {}
            event => anyhow::bail!("unexpected change before the marker: {event:?}"),
        }
        delete::<WtAccount>().where_(|account| account.id.eq(MARKER)).execute(client).await?;
        match self.next().await? {
            WatchEvent::Deleted(row) if row.id == MARKER => Ok(()),
            event => anyhow::bail!("unexpected change after the marker: {event:?}"),
        }
    }

    async fn stop(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

async fn streaming_watch<F>(client: &Arc<DinocoClient>, filter: F) -> anyhow::Result<Watcher>
where
    F: FnMut(&WtAccount) -> bool + Send + 'static,
{
    let mut watcher = Watcher::start(client, filter).await?;
    watcher.wait_until_streaming(client).await?;
    Ok(watcher)
}

fn created(event: WatchEvent<WtAccount>) -> WtAccount {
    match event {
        WatchEvent::Created(row) => row,
        event => panic!("expected Created, got {event:?}"),
    }
}

fn updated(event: WatchEvent<WtAccount>) -> (WtAccount, WtAccount) {
    match event {
        WatchEvent::Updated { before, after } => (before, after),
        event => panic!("expected Updated, got {event:?}"),
    }
}

fn deleted(event: WatchEvent<WtAccount>) -> WtAccount {
    match event {
        WatchEvent::Deleted(row) => row,
        event => panic!("expected Deleted, got {event:?}"),
    }
}

async fn streams_every_change_with_full_rows(client: Arc<DinocoClient>) -> anyhow::Result<()> {
    let mut watcher = streaming_watch(&client, |_| true).await?;

    let mut ana = account("ana", true);
    ana.bio = Some("Writes Rust".to_string());
    insert_into::<WtAccount>().value(&ana).execute(&*client).await?;
    assert_eq!(created(watcher.next().await?), ana);

    let closed = Utc.with_ymd_and_hms(2026, 3, 4, 5, 6, 7).single().expect("valid timestamp");
    update::<WtAccount>()
        .where_(|account| account.id.eq("ana"))
        .update(|account| {
            vec![
                account.email.set("ana@example.com"),
                account.status.set(WtStatus::Blocked),
                account.bio.set(None::<String>),
                account.closed_at.set(Some(closed)),
                account.visits.increment(1),
            ]
        })
        .execute(&*client)
        .await?;
    let (before, after) = updated(watcher.next().await?);
    assert_eq!(before, ana);
    let mut expected = ana.clone();
    expected.email = "ana@example.com".to_string();
    expected.status = WtStatus::Blocked;
    expected.bio = None;
    expected.closed_at = Some(closed);
    expected.visits = 4;
    assert_eq!(after, expected);

    delete::<WtAccount>().where_(|account| account.id.eq("ana")).execute(&*client).await?;
    assert_eq!(deleted(watcher.next().await?), expected);

    watcher.expect_nothing_more(&client).await?;
    watcher.stop().await;
    Ok(())
}

async fn sees_changes_made_with_plain_sql(client: Arc<DinocoClient>) -> anyhow::Result<()> {
    let mut watcher = streaming_watch(&client, |_| true).await?;
    insert_into::<WtAccount>().value(&account("raw", true)).execute(&*client).await?;
    created(watcher.next().await?);

    raw(&client, "UPDATE wt_account SET email = 'raw@sql.dev', active = false WHERE id = 'raw'").await?;
    let (before, after) = updated(watcher.next().await?);
    assert_eq!((before.email.as_str(), before.active), ("raw@dinoco.rs", true));
    assert_eq!((after.email.as_str(), after.active), ("raw@sql.dev", false));

    raw(&client, "DELETE FROM wt_account WHERE id = 'raw'").await?;
    assert_eq!(deleted(watcher.next().await?).email, "raw@sql.dev");

    watcher.expect_nothing_more(&client).await?;
    watcher.stop().await;
    Ok(())
}

async fn filter_delivers_updates_matching_before_or_after(client: Arc<DinocoClient>) -> anyhow::Result<()> {
    let mut watcher = streaming_watch(&client, |account| account.active).await?;
    let set_active = |id: &'static str, active: bool| {
        let client = Arc::clone(&client);
        async move {
            update::<WtAccount>()
                .where_(|account| account.id.eq(id))
                .update(|account| account.active.set(active))
                .execute(&*client)
                .await
        }
    };

    // Rows that never match the filter are not reported.
    insert_into::<WtAccount>().value(&account("idle", false)).execute(&*client).await?;
    set_active("idle", false).await?;

    insert_into::<WtAccount>().value(&account("bea", true)).execute(&*client).await?;
    assert_eq!(created(watcher.next().await?).id, "bea");

    // Leaving the filter: matched before.
    set_active("bea", false).await?;
    let (before, after) = updated(watcher.next().await?);
    assert_eq!((before.active, after.active), (true, false));

    // Entering it: matches after.
    set_active("idle", true).await?;
    let (before, after) = updated(watcher.next().await?);
    assert_eq!((before.id.as_str(), before.active, after.active), ("idle", false, true));

    // Deletions are checked against the deleted row.
    delete::<WtAccount>().where_(|account| account.id.eq("bea")).execute(&*client).await?;
    delete::<WtAccount>().where_(|account| account.id.eq("idle")).execute(&*client).await?;
    assert_eq!(deleted(watcher.next().await?).id, "idle");

    watcher.expect_nothing_more(&client).await?;
    watcher.stop().await;
    Ok(())
}

async fn multi_row_statements_arrive_row_by_row(client: Arc<DinocoClient>) -> anyhow::Result<()> {
    let mut watcher = streaming_watch(&client, |_| true).await?;
    let ids = ["m1", "m2", "m3"];
    insert_many::<WtAccount>()
        .values(ids.iter().map(|id| account(id, true)).collect::<Vec<_>>())
        .execute(&*client)
        .await?;
    let mut seen = Vec::new();
    for _ in ids {
        seen.push(created(watcher.next().await?).id);
    }
    seen.sort();
    assert_eq!(seen, ids);

    update_many::<WtAccount>()
        .where_(|account| account.id.batch(ids.map(String::from)))
        .update(|account| account.balance.set(99.0))
        .execute(&*client)
        .await?;
    for _ in ids {
        let (before, after) = updated(watcher.next().await?);
        assert_eq!((before.balance, after.balance), (10.5, 99.0));
    }

    delete_many::<WtAccount>().where_(|account| account.id.batch(ids.map(String::from))).execute(&*client).await?;
    for _ in ids {
        assert_eq!(deleted(watcher.next().await?).balance, 99.0);
    }

    watcher.expect_nothing_more(&client).await?;
    watcher.stop().await;
    Ok(())
}

async fn transactions_arrive_on_commit_and_rollbacks_never(client: Arc<DinocoClient>) -> anyhow::Result<()> {
    let mut watcher = streaming_watch(&client, |_| true).await?;

    transaction(&client, |tx| async move {
        insert_into::<WtAccount>().value(&account("tx", true)).execute(tx).await?;
        update::<WtAccount>()
            .where_(|account| account.id.eq("tx"))
            .update(|account| account.visits.set(7))
            .execute(tx)
            .await?;
        Ok(())
    })
    .await?;
    assert_eq!(created(watcher.next().await?).visits, 3);
    assert_eq!(updated(watcher.next().await?).1.visits, 7);

    let rolled_back = transaction(&client, |tx| async move {
        insert_into::<WtAccount>().value(&account("gone", true)).execute(tx).await?;
        Err::<(), anyhow::Error>(anyhow::anyhow!("roll back"))
    })
    .await;
    assert!(rolled_back.is_err());

    watcher.expect_nothing_more(&client).await?;
    watcher.stop().await;
    Ok(())
}

async fn async_handlers_run_in_commit_order(client: Arc<DinocoClient>) -> anyhow::Result<()> {
    let (sender, mut received) = unbounded_channel();
    let task = tokio::spawn({
        let client = Arc::clone(&client);
        async move {
            watch::<WtAccount>()
                .on_event(move |event| {
                    let sender = sender.clone();
                    async move {
                        // A handler slower than the writer: the next change
                        // waits for it.
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        if let WatchEvent::Created(row) = event {
                            sender.send(row.id).ok();
                        }
                        Ok::<(), anyhow::Error>(())
                    }
                })
                .observer(&client)
                .await
        }
    });

    // Probe until the watch streams.
    let mut streaming = false;
    for attempt in 0..60 {
        insert_into::<WtAccount>().value(&account(&format!("probe-{attempt}"), true)).execute(&*client).await?;
        if let Ok(Some(_)) = tokio::time::timeout(Duration::from_millis(500), received.recv()).await {
            streaming = true;
            break;
        }
    }
    assert!(streaming, "the watch never started streaming: finished = {}", task.is_finished());
    while tokio::time::timeout(Duration::from_millis(300), received.recv()).await.is_ok() {}

    for id in ["o1", "o2", "o3", "o4"] {
        insert_into::<WtAccount>().value(&account(id, true)).execute(&*client).await?;
    }
    let mut order = Vec::new();
    for _ in 0..4 {
        order.push(tokio::time::timeout(EVENT_TIMEOUT, received.recv()).await?.expect("event"));
    }
    assert_eq!(order, ["o1", "o2", "o3", "o4"]);

    task.abort();
    let _ = task.await;
    Ok(())
}

async fn handler_errors_stop_the_watch(client: Arc<DinocoClient>) -> anyhow::Result<()> {
    let task = tokio::spawn({
        let client = Arc::clone(&client);
        async move {
            watch::<WtAccount>()
                .on_event(|event| match event {
                    WatchEvent::Created(row) => Err(anyhow::anyhow!("refused {}", row.id)),
                    _ => Ok(()),
                })
                .observer(&client)
                .await
        }
    });

    for attempt in 0..60 {
        if task.is_finished() {
            break;
        }
        insert_into::<WtAccount>().value(&account(&format!("refused-{attempt}"), true)).execute(&*client).await?;
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let result = tokio::time::timeout(EVENT_TIMEOUT, task).await??;
    let Err(WatchError::Handler(error)) = result else {
        panic!("expected a handler error, got {result:?}");
    };
    assert!(error.to_string().starts_with("refused refused-"), "{error}");
    Ok(())
}

async fn tables_that_are_not_set_up_are_reported(client: Arc<DinocoClient>) -> anyhow::Result<()> {
    #[derive(Debug, Clone, Entity)]
    #[dinoco(table_name = "wt_missing", watch_changes)]
    pub struct WtMissing {
        #[dinoco(primary_key)]
        pub id: String,
    }

    let result = tokio::time::timeout(EVENT_TIMEOUT, watch::<WtMissing>().on_event(|_| {}).observer(&client)).await?;
    let Err(WatchError::NotConfigured { table, reason }) = result else {
        panic!("expected NotConfigured, got {result:?}");
    };
    assert_eq!(table, "wt_missing");
    assert!(reason.contains("wt_missing"), "{reason}");
    Ok(())
}

#[tokio::test]
async fn postgres_fills_large_values_an_update_left_unchanged() -> anyhow::Result<()> {
    run_on_postgres(|client| async move {
        // Stored out of line and uncompressed, so an update that does not
        // touch it logs it as "unchanged".
        raw(&client, "ALTER TABLE wt_account ALTER COLUMN bio SET STORAGE EXTERNAL").await?;
        let mut watcher = streaming_watch(&client, |_| true).await?;

        let mut large = account("large", true);
        large.bio = Some((0..20_000).map(|index| char::from(b'a' + (index * 7 % 26) as u8)).collect());
        insert_into::<WtAccount>().value(&large).execute(&*client).await?;
        assert_eq!(created(watcher.next().await?).bio, large.bio);

        update::<WtAccount>()
            .where_(|account| account.id.eq("large"))
            .update(|account| account.visits.set(100))
            .execute(&*client)
            .await?;
        let (before, after) = updated(watcher.next().await?);
        assert_eq!(before.bio, large.bio);
        assert_eq!(after.bio, large.bio);
        assert_eq!(after.visits, 100);

        watcher.stop().await;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn postgres_requires_full_replica_identity() -> anyhow::Result<()> {
    run_on_postgres(|client| async move {
        raw(&client, "ALTER TABLE wt_account REPLICA IDENTITY DEFAULT").await?;
        let result =
            tokio::time::timeout(EVENT_TIMEOUT, watch::<WtAccount>().on_event(|_| {}).observer(&client)).await?;
        let Err(WatchError::NotConfigured { reason, .. }) = result else {
            panic!("expected NotConfigured, got {result:?}");
        };
        assert!(reason.contains("REPLICA IDENTITY FULL"), "{reason}");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn postgres_pgbouncer_clients_need_a_replication_url() -> anyhow::Result<()> {
    let _guard = POSTGRES_TEST_LOCK.lock().await;
    let client = DinocoClient::new(Backend::PgBouncer(dinoco::PgBouncerAdapter::new(POSTGRES_URL).await?));
    let result = watch::<WtAccount>().on_event(|_| {}).observer(&client).await;
    let Err(WatchError::NotConfigured { reason, .. }) = result else {
        panic!("expected NotConfigured, got {result:?}");
    };
    assert!(reason.contains("replication_url"), "{reason}");
    Ok(())
}

#[tokio::test]
async fn sqlite_is_not_supported() -> anyhow::Result<()> {
    let client = TestAmbient::new()
        .schema(concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/watch/schema.dinoco"))
        .create()
        .await?;
    let result = watch::<WtAccount>().on_event(|_| {}).observer(&client).await;
    assert!(matches!(result, Err(WatchError::Unsupported("SQLite"))), "{result:?}");
    Ok(())
}

#[tokio::test]
async fn the_watch_future_can_be_spawned() {
    fn assert_send<T: Send>(_: &T) {}
    let client = DinocoClient::new(Backend::Mysql(MySqlAdapter::new(MYSQL_URL)));
    let future = watch::<WtAccount>()
        .filter(|account| account.active)
        .on_event(|event| async move {
            let _ = event;
            Ok::<(), std::io::Error>(())
        })
        .observer(&client);
    assert_send(&future);
}

async fn raw(client: &DinocoClient, sql: &str) -> anyhow::Result<()> {
    match client.databases()[0].backend() {
        Backend::Postgres(adapter) => adapter.execute(sql, &[]).await?,
        Backend::Mysql(adapter) => adapter.execute(sql, &[]).await?,
        _ => anyhow::bail!("raw SQL runs on PostgreSQL and MySQL only"),
    };
    Ok(())
}

async fn run_on_postgres<F, Fut>(scenario: F) -> anyhow::Result<()>
where
    F: FnOnce(Arc<DinocoClient>) -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    let _guard = POSTGRES_TEST_LOCK.lock().await;
    let adapter = PostgresAdapter::direct(POSTGRES_URL).await?;
    adapter.execute(&format!("DROP PUBLICATION IF EXISTS dinoco_watch_{TABLE}"), &[]).await?;
    drop_table(&adapter, TABLE).await?;
    for statement in adapter.compile_drop_enum_migration(DropEnumMigration { name: "WtStatus".to_string() }) {
        adapter.execute(&statement, &[]).await?;
    }
    for statement in adapter.compile_create_enum_migration(CreateEnumMigration {
        name: "WtStatus".to_string(),
        values: vec!["Active".to_string(), "Blocked".to_string()],
    }) {
        adapter.execute(&statement, &[]).await?;
    }
    create_account_table(&adapter).await?;
    adapter.execute(&format!("ALTER TABLE {TABLE} REPLICA IDENTITY FULL"), &[]).await?;
    adapter
        .execute(
            &format!(
                "CREATE PUBLICATION dinoco_watch_{TABLE} FOR TABLE {TABLE} WITH (publish = 'insert, update, delete')"
            ),
            &[],
        )
        .await?;

    // Watches connect with this URL; the primary one stays the pool's.
    let client = DinocoClient::new(Backend::Postgres(adapter))
        .with_replication_url(format!("{POSTGRES_URL}?application_name=dinoco_watch_tests"));
    scenario(Arc::new(client)).await
}

async fn run_on_mysql<F, Fut>(scenario: F) -> anyhow::Result<()>
where
    F: FnOnce(Arc<DinocoClient>) -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    let _guard = MYSQL_TEST_LOCK.lock().await;
    let adapter = MySqlAdapter::new(MYSQL_URL);
    drop_table(&adapter, TABLE).await?;
    create_account_table(&adapter).await?;
    scenario(Arc::new(DinocoClient::new(Backend::Mysql(adapter)))).await
}

async fn create_account_table<A>(adapter: &A) -> anyhow::Result<()>
where
    A: DinocoAdapter + DinocoSqlCompiler,
{
    let status = MigrationColumnType::Enum {
        name: "WtStatus".to_string(),
        values: vec!["Active".to_string(), "Blocked".to_string()],
    };
    create_table(
        adapter,
        TABLE,
        vec![
            primary(column("id", MigrationColumnType::String)),
            column("email", MigrationColumnType::String),
            column("active", MigrationColumnType::Boolean),
            column("balance", MigrationColumnType::Float),
            column("visits", MigrationColumnType::Integer),
            column("status", status),
            nullable(column("bio", MigrationColumnType::Text)),
            nullable(column("profile", MigrationColumnType::Json)),
            column("joined_at", MigrationColumnType::DateTime),
            nullable(column("closed_at", MigrationColumnType::DateTime)),
        ],
    )
    .await
}
