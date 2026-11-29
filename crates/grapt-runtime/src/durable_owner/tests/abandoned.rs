//! An owner whose caller stopped waiting on a write refuses to go on, so a
//! retry cannot repeat a write the writer thread committed anyway.
use super::*;
use grapt_inbox::InboxGatewayOwner;
use grapt_store::commit_executor::CommitExecutor;
use grapt_store::gateway::GatewayConfig;
use std::sync::mpsc;
use std::time::Duration;

/// Holds the first commit until the witness releases it; later commits pass.
#[derive(Debug)]
struct CommitGate {
    once: Mutex<Option<(mpsc::SyncSender<()>, mpsc::Receiver<()>)>>,
}

impl CommitExecutor for CommitGate {
    fn execute(&self, work: &mut dyn FnMut()) {
        let gate = self.once.lock().ok().and_then(|mut once| once.take());
        if let Some((entered, release)) = gate {
            let _entered = entered.send(());
            let _released = release.recv();
        }
        work();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_abandoned_opening_refuses_a_retry_instead_of_opening_twice(
) -> Result<(), Box<dyn std::error::Error>> {
    let scratch = Scratch::new("abandoned-opening");
    let gateway =
        InboxGatewayOwner::start(EventStore::open_in_memory()?, GatewayConfig::default())?;
    let mut owner = DurableAttemptOwner::elect_owned(
        gateway.handle(),
        scratch.artifacts(),
        Arc::new(FrozenClock),
        Arc::new(CountingIds::default()),
        RecordingSink::default(),
        session(),
        step(1),
        None,
    )
    .await?;
    let (entered, entered_rx) = mpsc::sync_channel(1);
    let (release, release_rx) = mpsc::sync_channel(1);
    let gate = Arc::new(CommitGate {
        once: Mutex::new(Some((entered, release_rx))),
    }) as Arc<dyn CommitExecutor>;
    gateway
        .handle()
        .exclusive(move |inbox| inbox.store_mut().install_commit_executor(gate))
        .await?;

    {
        let opening = owner.commit(started("pat_abandoned"));
        tokio::pin!(opening);
        let reached =
            tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(10)));
        tokio::select! {
            answered = &mut opening => panic!("the opening answered inside its COMMIT: {answered:?}"),
            reached = reached => reached??,
        }
    }
    release.send(())?;

    let retried = owner.commit(started("pat_abandoned")).await;
    assert!(retried.is_err(), "an abandoned owner must refuse a retry");
    let openings: i64 = gateway
        .handle()
        .read_store(|store| {
            store.connection().query_row(
                "SELECT COUNT(*) FROM event WHERE type LIKE 'session.assistant-message.opened.%'",
                [],
                |row| row.get(0),
            )
        })
        .await??;
    assert_eq!(openings, 1, "the abandoned opening committed exactly once");
    drop(owner);
    gateway.close().await?;
    Ok(())
}
