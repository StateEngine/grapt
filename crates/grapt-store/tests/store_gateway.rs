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

    fn path(&self) -> PathBuf {
        self.0.join("events.db")
    }

    fn store(&self) -> TestResult<EventStore> {
        let store = EventStore::open(&self.path(), "store-gateway-fixture")?;
        store
            .connection()
            .execute_batch("CREATE TABLE IF NOT EXISTS probe (name TEXT PRIMARY KEY)")?;
        Ok(store)
    }

    fn start(&self, config: GatewayConfig) -> TestResult<StoreGateway> {
        Ok(StoreGateway::start(self.store()?, config)?)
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
    let owner = root.start(GatewayConfig {
        queue: 1,
        ..GatewayConfig::default()
    })?;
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
    assert_eq!((stats.writes, stats.failures), (2, 0), "{stats:?}");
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

fn denied(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(code, _)
            if code.code == rusqlite::ErrorCode::AuthorizationForStatementDenied
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transaction_control_inside_a_unit_is_refused_and_its_group_still_commits() -> TestResult {
    let root = Root::new()?;
    let owner = root.start(GatewayConfig::default())?;
    let gateway = owner.handle();
    let session = "ses_sealed_peer";
    let writer = gateway
        .exclusive(move |store| -> TestResult<_> {
            let aggregate = AggregateId::Session(session.parse()?);
            store.elect_writer(&aggregate)?;
            Ok(store.fencing_token(&aggregate)?)
        })
        .await??;
    let (release, held) = hold(&gateway).await?;
    let handle = gateway.clone();
    let peer = tokio::spawn(async move {
        handle
            .write_full(move |tx| -> Result<(), TestFailure> {
                let id: EventId = "evt_sealed_peer".parse()?;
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
                insert(tx, "peer")?;
                Ok(())
            })
            .await
    });
    queued_until(&gateway, 1).await?;
    let control = [
        "COMMIT",
        "ROLLBACK",
        "BEGIN",
        "SAVEPOINT intruder",
        "RELEASE grapt_unit",
        "ROLLBACK TO grapt_unit",
    ];
    let mut intruders = Vec::new();
    for (index, sql) in control.into_iter().enumerate() {
        let handle = gateway.clone();
        intruders.push(tokio::spawn(async move {
            handle
                .write_full(move |tx| {
                    insert(tx, &format!("intruder-{index}"))?;
                    tx.execute_batch(sql)
                })
                .await
        }));
        queued_until(&gateway, index + 2).await?;
    }
    drop(release);
    held.await??;
    for (sql, intruder) in control.into_iter().zip(intruders) {
        match intruder.await? {
            Err(WriteFailure::Refused(error)) if denied(&error) => {}
            other => return Err(format!("{sql} inside a unit: {other:?}").into()),
        }
    }
    let peer = peer.await?.map_err(|error| error.to_string())?;
    assert_eq!(peer.notices.len(), 1);
    assert_eq!(names(&gateway).await?, ["peer"]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn statements_cached_before_the_seal_cannot_control_a_unit() -> TestResult {
    let root = Root::new()?;
    let owner = root.start(GatewayConfig::default())?;
    let gateway = owner.handle();
    let control = ["ROLLBACK TO grapt_unit", "RELEASE grapt_unit", "COMMIT"];
    // A first unit settles the gateway's own schema, so no later schema
    // change forces SQLite to recompile what is cached below.
    gateway.write_full(|tx| insert(tx, "earlier")).await?;
    // Compiled outside any unit, so the seal never saw them.
    gateway
        .exclusive(move |store| -> rusqlite::Result<()> {
            for sql in control {
                drop(store.connection().prepare_cached(sql)?);
            }
            Ok(())
        })
        .await??;
    let (release, held) = hold(&gateway).await?;
    let handle = gateway.clone();
    let peer = tokio::spawn(async move { handle.write_full(|tx| insert(tx, "peer")).await });
    queued_until(&gateway, 1).await?;
    let mut intruders = Vec::new();
    for (index, sql) in control.into_iter().enumerate() {
        let handle = gateway.clone();
        intruders.push(tokio::spawn(async move {
            handle
                .write_full(move |tx| {
                    insert(tx, &format!("intruder-{index}"))?;
                    tx.prepare_cached(sql)?.execute([])
                })
                .await
        }));
        queued_until(&gateway, index + 2).await?;
    }
    drop(release);
    held.await??;
    for (sql, intruder) in control.into_iter().zip(intruders) {
        match intruder.await? {
            Err(WriteFailure::Refused(error)) if denied(&error) => {}
            other => return Err(format!("cached {sql} inside a unit: {other:?}").into()),
        }
    }
    assert!(matches!(peer.await?, Ok(Committed { value: 1, .. })));
    assert_eq!(names(&gateway).await?, ["earlier", "peer"]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_exclusive_job_never_leaves_the_writer_inside_a_transaction() -> TestResult {
    let root = Root::new()?;
    let owner = root.start(GatewayConfig::default())?;
    let gateway = owner.handle();
    let panicked = gateway
        .exclusive(|store| -> rusqlite::Result<()> {
            store
                .connection()
                .execute_batch("BEGIN IMMEDIATE; INSERT INTO probe (name) VALUES ('open')")?;
            panic!("exclusive job panicked inside its transaction")
        })
        .await;
    assert!(
        matches!(panicked, Err(GatewayError::ExclusivePanicked)),
        "{panicked:?}"
    );
    let left = gateway
        .exclusive(|store| {
            store
                .connection()
                .execute_batch("BEGIN IMMEDIATE; INSERT INTO probe (name) VALUES ('left')")
        })
        .await;
    assert!(matches!(left, Err(GatewayError::LeftOpen)), "{left:?}");
    let committed = gateway
        .exclusive(|store| -> TestResult {
            let tx = store.governed_transaction()?;
            insert(&tx, "committed")?;
            tx.commit()?.discard();
            panic!("exclusive job panicked after its commit")
        })
        .await;
    assert!(
        matches!(committed, Err(GatewayError::ExclusivePanicked)),
        "{committed:?}"
    );
    gateway.write_full(|tx| insert(tx, "after")).await?;
    assert_eq!(names(&gateway).await?, ["after", "committed"]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_cancelled_while_its_transaction_waits_for_the_lock_never_runs() -> TestResult {
    let root = Root::new()?;
    let owner = root.start(GatewayConfig::default())?;
    let gateway = owner.handle();
    let blocker = rusqlite::Connection::open(root.path())?;
    blocker.execute_batch("BEGIN IMMEDIATE")?;
    let handle = gateway.clone();
    let waiting =
        tokio::spawn(async move { handle.write_full(|tx| insert(tx, "cancelled")).await });
    // Long enough for the writer to take the unit and wait in BEGIN.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(gateway.queued(), 0);
    waiting.abort();
    assert!(waiting.await.is_err_and(|error| error.is_cancelled()));
    blocker.execute_batch("COMMIT")?;
    gateway.write_full(|tx| insert(tx, "later")).await?;
    assert_eq!(names(&gateway).await?, ["later"]);
    Ok(())
}

#[test]
fn reads_are_bounded_skipped_when_abandoned_and_refused_after_close() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(1)
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let root = Root::new()?;
        let owner = root.start(GatewayConfig {
            reads: 2,
            ..GatewayConfig::default()
        })?;
        let gateway = owner.handle();
        let (started, running) = mpsc::channel();
        let (release, wait) = mpsc::channel::<()>();
        let handle = gateway.clone();
        let first = tokio::spawn(async move {
            handle
                .read(move |_| {
                    let _ = started.send(());
                    let _ = wait.recv();
                })
                .await
        });
        running.recv_timeout(Duration::from_secs(10))?;
        let ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&ran);
        let handle = gateway.clone();
        let abandoned = tokio::spawn(async move {
            handle
                .read(move |_| flag.store(true, std::sync::atomic::Ordering::SeqCst))
                .await
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        let stalled = gateway.read(|_| ()).await;
        assert!(
            matches!(stalled, Err(GatewayError::StorageStalled)),
            "{stalled:?}"
        );
        abandoned.abort();
        assert!(abandoned.await.is_err_and(|error| error.is_cancelled()));
        drop(release);
        first.await??;
        // The single blocking thread runs the abandoned read before `close`
        // joins the writer on it.
        owner.close().await?;
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
        let after = gateway.read(|_| ()).await;
        assert!(matches!(after, Err(GatewayError::Closed)), "{after:?}");
        Ok(())
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exclusive_writes_are_checkpointed_and_close_restores_the_autocheckpoint() -> TestResult {
    let root = Root::new()?;
    let store = root.store()?;
    store
        .connection()
        .pragma_update(None, "wal_autocheckpoint", 500)?;
    let owner = StoreGateway::start(store, GatewayConfig::default())?;
    let gateway = owner.handle();
    gateway
        .exclusive(|store| -> TestResult {
            let tx = store.governed_transaction()?;
            insert(&tx, "exclusive")?;
            tx.commit()?.discard();
            Ok(())
        })
        .await??;
    let mut stats = gateway.checkpoints();
    for _ in 0..5_000 {
        if stats.complete > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
        stats = gateway.checkpoints();
    }
    assert!(stats.complete > 0, "{stats:?}");
    let store = owner.close().await?;
    let restored: i64 =
        store
            .connection()
            .pragma_query_value(None, "wal_autocheckpoint", |row| row.get(0))?;
    assert_eq!(restored, 500);
    Ok(())
}

/// Renaming an open database is refused on Windows; the identity check it
/// exercises is shared with the read pool, which covers both platforms.
#[cfg(unix)]
#[test]
fn a_replaced_database_path_refuses_the_checkpoint_connection() -> TestResult {
    let root = Root::new()?;
    let store = root.store()?;
    let _readers = store.read_pool()?.ok_or("file store has no reader pool")?;
    std::fs::rename(root.path(), root.0.join("moved.db"))?;
    rusqlite::Connection::open(root.path())?.execute_batch("CREATE TABLE stranger (x)")?;
    let started = StoreGateway::start(store, GatewayConfig::default());
    assert!(
        matches!(started, Err(GatewayError::Start(_))),
        "{started:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_read_runs_after_close_returns() -> TestResult {
    let root = Root::new()?;
    let store = root.store()?;
    let pool = store.read_pool()?.ok_or("file store has no reader pool")?;
    let owner = StoreGateway::start(store, GatewayConfig::default())?;
    let gateway = owner.handle();
    // Every reader lent out, so the admitted read waits in its checkout.
    let leases = (0..grapt_store::read_pool::READ_CAPACITY)
        .map(|_| pool.checkout())
        .collect::<Result<Vec<_>, _>>()?;
    let ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = std::sync::Arc::clone(&ran);
    let handle = gateway.clone();
    let reading = tokio::spawn(async move {
        handle
            .read(move |_| flag.store(true, std::sync::atomic::Ordering::SeqCst))
            .await
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let closing = tokio::spawn(owner.close());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !closing.is_finished(),
        "close returned with a read admitted"
    );
    for lease in leases {
        lease.finish()?;
    }
    closing.await??;
    let read = reading.await?;
    assert!(matches!(read, Err(GatewayError::Closed)), "{read:?}");
    assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_close_still_refuses_every_handle() -> TestResult {
    let root = Root::new()?;
    let owner = root.start(GatewayConfig {
        queue: 1,
        ..GatewayConfig::default()
    })?;
    let gateway = owner.handle();
    let (release, held) = hold(&gateway).await?;
    let handle = gateway.clone();
    let queued = tokio::spawn(async move { handle.write_full(|tx| insert(tx, "queued")).await });
    queued_until(&gateway, 1).await?;
    // The full queue keeps `close` waiting until the timeout cancels it.
    let cancelled = tokio::time::timeout(Duration::from_millis(100), owner.close()).await;
    assert!(cancelled.is_err(), "close finished under a full queue");
    let write = gateway.write_full(|tx| insert(tx, "after")).await;
    assert!(
        matches!(write, Err(WriteFailure::Gateway(GatewayError::Closed))),
        "{write:?}"
    );
    let read = gateway.read(|_| ()).await;
    assert!(matches!(read, Err(GatewayError::Closed)), "{read:?}");
    drop(release);
    held.await??;
    assert!(matches!(queued.await?, Ok(Committed { value: 1, .. })));
    Ok(())
}
