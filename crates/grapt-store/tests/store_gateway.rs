//! The store gateway through its public surface: concurrent callers, the
//! durability split, unit isolation inside a grouped transaction, a full
//! queue, and a caller that stops waiting.
use grapt_store::gateway::{
    Committed, Durability, GatewayConfig, GatewayError, GatewayHandle, StoreGateway, WriteFailure,
};
use grapt_store::{AggregateId, AppendInput, EventStore, GovernedTransaction, OsRandomIds};
use grapt_types::{EventId, EventVersion, IdAuthority};
use serde_json::json;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;
use tokio::task::JoinHandle;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

struct Root(PathBuf);

impl Root {
    fn new() -> TestResult<Self> {
        let ids = OsRandomIds::seed()?;
        let root = std::env::temp_dir().join(format!("store-gateway-{}", ids.mint().as_str()));
        std::fs::create_dir(&root)?;
        Ok(Self(root))
    }

    fn start(&self, config: GatewayConfig) -> TestResult<StoreGateway> {
        let store = EventStore::open(&self.0.join("events.db"), "store-gateway-fixture")?;
        store
            .connection()
            .execute_batch("CREATE TABLE probe (name TEXT PRIMARY KEY)")?;
        Ok(StoreGateway::start(store, config)?)
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _removed = std::fs::remove_dir_all(&self.0);
    }
}

fn insert(tx: &GovernedTransaction<'_>, name: &str) -> rusqlite::Result<usize> {
    tx.execute("INSERT INTO probe (name) VALUES (?1)", [name])
}

async fn names(gateway: &GatewayHandle) -> TestResult<Vec<String>> {
    let read = gateway.read(|store| {
        let mut statement = store
            .connection()
            .prepare("SELECT name FROM probe ORDER BY name")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
    });
    Ok(read.await??)
}

/// Park the writer thread inside an exclusive job until the sender is used
/// or dropped, so later work queues behind it.
async fn hold(gateway: &GatewayHandle) -> TestResult<(mpsc::Sender<()>, JoinHandle<TestResult>)> {
    let (started, running) = mpsc::channel();
    let (release, wait) = mpsc::channel::<()>();
    let handle = gateway.clone();
    let task = tokio::spawn(async move {
        handle
            .exclusive(move |_store| {
                let _ = started.send(());
                let _ = wait.recv();
            })
            .await?;
        Ok(())
    });
    tokio::task::spawn_blocking(move || running.recv()).await??;
    Ok((release, task))
}

async fn queued_until(gateway: &GatewayHandle, depth: usize) -> TestResult {
    for _ in 0..5_000 {
        if gateway.queued() == depth {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    Err(format!("queue never reached {depth}; it holds {}", gateway.queued()).into())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_writers_each_commit_once_and_readers_see_every_commit() -> TestResult {
    let root = Root::new()?;
    let owner = root.start(GatewayConfig::default())?;
    let gateway = owner.handle();
    let mut tasks = Vec::new();
    for index in 0..64 {
        let handle = gateway.clone();
        tasks.push(tokio::spawn(async move {
            let name = format!("writer-{index:02}");
            let durability = if index % 2 == 0 {
                Durability::Full
            } else {
                Durability::Normal
            };
            handle
                .write(durability, move |tx| insert(tx, &name))
                .await
                .map(|committed| committed.value)
        }));
    }
    for task in tasks {
        assert!(matches!(task.await?, Ok(1)));
    }
    let seen = names(&gateway).await?;
    assert_eq!(seen.len(), 64);
    assert_eq!(seen.first().map(String::as_str), Some("writer-00"));
    assert_eq!(seen.last().map(String::as_str), Some("writer-63"));
    let store = owner.close().await?;
    let stored: i64 = store
        .connection()
        .query_row("SELECT COUNT(*) FROM probe", [], |row| row.get(0))?;
    assert_eq!(stored, 64);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_and_normal_writes_commit_under_their_own_synchronous_level() -> TestResult {
    let root = Root::new()?;
    let owner = root.start(GatewayConfig::default())?;
    let gateway = owner.handle();
    let level = |tx: &GovernedTransaction<'_>| -> rusqlite::Result<(i64, bool)> {
        let synchronous = tx.pragma_query_value(None, "synchronous", |row| row.get(0))?;
        Ok((synchronous, tx.require_durable_commit().is_ok()))
    };
    let full = gateway.write_full(level).await?.value;
    let normal = gateway.write_normal(level).await?.value;
    assert_eq!(full, (2, true));
    assert_eq!(normal, (1, false));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_unit_rolls_back_alone_inside_a_grouped_transaction() -> TestResult {
    let root = Root::new()?;
    let owner = root.start(GatewayConfig::default())?;
    let gateway = owner.handle();
    let sessions = [
        "ses_unit_kept",
        "ses_unit_refused",
        "ses_unit_panicked",
        "ses_unit_after",
    ];
    let writers = gateway
        .exclusive(move |store| -> TestResult<Vec<_>> {
            let mut writers = Vec::new();
            for session in sessions {
                let aggregate = AggregateId::Session(session.parse()?);
                store.elect_writer(&aggregate)?;
                writers.push(store.fencing_token(&aggregate)?);
            }
            Ok(writers)
        })
        .await??;
    let (release, held) = hold(&gateway).await?;
    let mut units = Vec::new();
    for (index, (session, writer)) in sessions.into_iter().zip(writers).enumerate() {
        let handle = gateway.clone();
        units.push(tokio::spawn(async move {
            handle
                .write_full(move |tx| -> Result<usize, TestFailure> {
                    let id: EventId = format!("evt_unit_{index}").parse()?;
                    let created = json!({ "sessionID": session, "info": { "id": session } });
                    let input = AppendInput {
                        id: &id,
                        aggregate: AggregateId::Session(session.parse()?),
                        writer,
                        kind_name: "session.created",
                        version: EventVersion::new(1).ok_or("version 1")?,
                        created_ms: 1_786_060_800_000,
                        data: &created,
                    };
                    EventStore::append_within(tx, input, &mut [])?;
                    insert(tx, &format!("unit-{index}"))?;
                    match index {
                        1 => Err("refused after writing".into()),
                        2 => panic!("unit panicked after writing"),
                        _ => Ok(index),
                    }
                })
                .await
        }));
        queued_until(&gateway, index + 1).await?;
    }
    drop(release);
    held.await??;
    let mut outcomes = Vec::new();
    for unit in units {
        outcomes.push(unit.await?);
    }
    let notices = |outcome: &Result<Committed<usize>, WriteFailure<TestFailure>>| match outcome {
        Ok(committed) => Some(committed.notices.len()),
        Err(_) => None,
    };
    assert_eq!(
        outcomes.iter().map(notices).collect::<Vec<_>>(),
        [Some(1), None, None, Some(1)]
    );
    assert!(matches!(outcomes[1], Err(WriteFailure::Refused(_))));
    assert!(matches!(
        outcomes[2],
        Err(WriteFailure::Gateway(GatewayError::Panicked))
    ));
    assert_eq!(names(&gateway).await?, ["unit-0", "unit-3"]);
    let events = gateway
        .read(|store| {
            store
                .connection()
                .query_row("SELECT COUNT(*) FROM event", [], |row| row.get::<_, i64>(0))
        })
        .await??;
    assert_eq!(events, 2);
    Ok(())
}

type TestFailure = Box<dyn std::error::Error + Send + Sync>;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_queue_refuses_at_once_and_queues_nothing() -> TestResult {
    let root = Root::new()?;
    let owner = root.start(GatewayConfig { queue: 1, group: 8 })?;
    let gateway = owner.handle();
    let (release, held) = hold(&gateway).await?;
    let handle = gateway.clone();
    let first = tokio::spawn(async move { handle.write_full(|tx| insert(tx, "queued")).await });
    queued_until(&gateway, 1).await?;
    let refused = gateway.write_full(|tx| insert(tx, "refused")).await;
    assert!(matches!(
        refused,
        Err(WriteFailure::Gateway(GatewayError::StorageStalled))
    ));
    drop(release);
    held.await??;
    assert!(matches!(first.await?, Ok(Committed { value: 1, .. })));
    assert_eq!(names(&gateway).await?, ["queued"]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_whose_caller_stopped_waiting_before_it_began_never_runs() -> TestResult {
    let root = Root::new()?;
    let owner = root.start(GatewayConfig::default())?;
    let gateway = owner.handle();
    let (release, held) = hold(&gateway).await?;
    let handle = gateway.clone();
    let abandoned =
        tokio::spawn(async move { handle.write_full(|tx| insert(tx, "abandoned")).await });
    queued_until(&gateway, 1).await?;
    abandoned.abort();
    assert!(abandoned.await.is_err_and(|error| error.is_cancelled()));
    drop(release);
    held.await??;
    gateway.write_full(|tx| insert(tx, "later")).await?;
    assert_eq!(names(&gateway).await?, ["later"]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn commits_reach_the_checkpoint_thread_and_close_returns_the_store() -> TestResult {
    let root = Root::new()?;
    let owner = root.start(GatewayConfig::default())?;
    let gateway = owner.handle();
    let autocheckpoint = gateway
        .exclusive(|store| {
            store
                .connection()
                .pragma_query_value(None, "wal_autocheckpoint", |row| row.get::<_, i64>(0))
        })
        .await??;
    assert_eq!(autocheckpoint, 0);
    gateway.write_full(|tx| insert(tx, "checkpointed")).await?;
    let mut stats = gateway.checkpoints();
    for _ in 0..5_000 {
        if stats.complete > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
        stats = gateway.checkpoints();
    }
    assert!(stats.running);
    assert_eq!((stats.commits, stats.failures), (1, 0), "{stats:?}");
    assert!(stats.complete > 0, "{stats:?}");
    let handle = gateway.clone();
    // A live handle must not keep the writer open past close.
    let store = tokio::time::timeout(Duration::from_secs(10), owner.close()).await??;
    assert!(matches!(
        handle.write_full(|tx| insert(tx, "after close")).await,
        Err(WriteFailure::Gateway(GatewayError::Closed))
    ));
    let stored: String = store
        .connection()
        .query_row("SELECT name FROM probe", [], |row| row.get(0))?;
    assert_eq!(stored, "checkpointed");
    Ok(())
}
