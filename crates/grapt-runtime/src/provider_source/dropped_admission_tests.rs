//! A caller that stops waiting mid-admission on the store's writer thread
//! leaves neither a second receipt nor a stuck summary claim.
use std::sync::mpsc;

use grapt_inbox::{InboxGateway, InboxGatewayOwner};
use grapt_store::commit_executor::CommitExecutor;
use grapt_store::gateway::GatewayConfig;

use super::custody_commit_tests::CommitGate;
use super::*;
use crate::{step_interrupt, CompactionContext};

const WAIT: Duration = Duration::from_secs(10);

struct Threaded {
    gateway: InboxGatewayOwner,
    source: ProviderAttemptSource<Box<dyn AttemptPlan>>,
    step: StepNumber,
}

/// A source on a started writer thread, with `gate` holding a commit when set.
async fn threaded(label: &str, gate: Option<Arc<CommitGate>>) -> Threaded {
    let session: SessionId = match label.parse() {
        Ok(session) => session,
        Err(error) => panic!("session id must parse: {error}"),
    };
    let aggregate = AggregateId::Session(session.clone());
    let mut store = match EventStore::open_in_memory() {
        Ok(store) => store,
        Err(error) => panic!("in-memory store must open: {error}"),
    };
    let writer = match store
        .elect_writer(&aggregate)
        .and_then(|_| store.fencing_token(&aggregate))
    {
        Ok(writer) => writer,
        Err(error) => panic!("the Session writer must elect: {error}"),
    };
    let gateway = match InboxGatewayOwner::start(store, GatewayConfig::default()) {
        Ok(gateway) => gateway,
        Err(error) => panic!("the inbox gateway must start: {error}"),
    };
    if let Some(gate) = gate {
        let installed = gate as Arc<dyn CommitExecutor>;
        if let Err(error) = gateway
            .handle()
            .exclusive(move |inbox| inbox.store_mut().install_commit_executor(installed))
            .await
        {
            panic!("the commit gate must install: {error}");
        }
    }
    let opener = Arc::new(AttemptOpener::deterministic(
        [
            transcript_script(),
            transcript_script(),
            transcript_script(),
        ],
        route(),
        credential(),
    ));
    let Some(step) = StepNumber::new(1) else {
        panic!("Step 1 must be positive")
    };
    let terminal: EventId = match "evt_dropped_admission".parse() {
        Ok(id) => id,
        Err(error) => panic!("event id must parse: {error}"),
    };
    let mut source = ProviderAttemptSource::new(
        opener,
        gateway.handle(),
        Arc::new(SeqAttemptIds(AtomicUsize::new(0))),
        Arc::new(TestClock),
        session,
        ceiling(),
        Box::new(RegistryPlan {
            registry: ModelRegistry::install(catalog(label)),
        }) as Box<dyn AttemptPlan>,
    );
    source.begin_step(StepTerminalHandoff::new(
        step,
        terminal,
        TestClock.now_ms(),
        writer,
    ));
    Threaded {
        gateway,
        source,
        step,
    }
}

async fn signalled(entered: mpsc::Receiver<()>) {
    match tokio::task::spawn_blocking(move || entered.recv_timeout(WAIT)).await {
        Ok(Ok(())) => {}
        other => panic!("the writer never reached the held point: {other:?}"),
    }
}

async fn receipt_exists(gateway: &InboxGateway, id: &str) -> bool {
    let probe = attempt(id);
    match gateway
        .exclusive(move |inbox| inbox.store().attempt_receipt(&probe, ceiling()))
        .await
    {
        Ok(Ok(record)) => record.is_some(),
        other => panic!("the receipt must be readable: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_admission_committed_after_its_caller_dropped_is_never_minted_twice() {
    let (entered, entered_rx) = mpsc::sync_channel(1);
    let (release, release_rx) = mpsc::sync_channel(1);
    let gate = Arc::new(CommitGate::holding_first(entered, release_rx));
    let mut threaded = threaded("ses_dropped_reply", Some(gate)).await;
    let step = threaded.step;
    {
        let admission = threaded.source.admit(step, 1, HistoryGeneration::new(0));
        tokio::pin!(admission);
        tokio::select! {
            _ = &mut admission => panic!("the admission answered before its COMMIT"),
            () = signalled(entered_rx) => {}
        }
    }
    let _released = release.send(());

    // The retry must not admit beside the receipt that committed late.
    let _retry = threaded
        .source
        .admit(step, 1, HistoryGeneration::new(0))
        .await;
    let handle = threaded.gateway.handle();
    assert!(receipt_exists(&handle, "pat_u2_1").await);
    assert!(!receipt_exists(&handle, "pat_u2_2").await);
    assert_eq!(threaded.source.ledger().held(), 1);
    if let Err(error) = threaded.gateway.close().await {
        panic!("the gateway must close cleanly: {error}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_summary_call_dropped_during_its_history_read_leaves_nothing_claimed() {
    let mut threaded = threaded("ses_dropped_summary", None).await;
    let step = threaded.step;
    let generation = HistoryGeneration::new(0);
    let _first = threaded.source.admit(step, 1, generation).await;
    assert_eq!(
        threaded.source.ledger().held(),
        1,
        "the coding attempt must admit"
    );
    let mut port = threaded.source.compaction_call();
    let (_handle, cancellation) = step_interrupt();
    let context = CompactionContext {
        trigger: grapt_types::CompactionTrigger::ContextOverflow,
        step,
        preceding_ordinal: 1,
        generation,
        cancellation,
        max_attempts: crate::step::MAX_TOTAL_ATTEMPTS,
    };
    let mut planner = RegistryPlan {
        registry: ModelRegistry::install(catalog("ses-dropped-summary-plan")),
    };

    // Hold the writer so the call's history read waits, then stop waiting.
    let (entered, entered_rx) = mpsc::sync_channel(1);
    let (release, release_rx) = mpsc::sync_channel::<()>(1);
    let handle = threaded.gateway.handle();
    let blocker = tokio::spawn(async move {
        handle
            .exclusive(move |_| {
                let _entered = entered.send(());
                let _released = release_rx.recv_timeout(WAIT);
            })
            .await
    });
    signalled(entered_rx).await;
    let planned = match planner.plan(step, 2, generation) {
        Ok(planned) => planned,
        Err(error) => panic!("the summary must plan: {error:?}"),
    };
    let dropped = tokio::time::timeout(
        Duration::from_millis(50),
        port.run(context.clone(), planned, RecordingOwner::new()),
    )
    .await;
    assert!(dropped.is_err(), "the call must still be reading history");
    let _released = release.send(());
    if !matches!(blocker.await, Ok(Ok(()))) {
        panic!("the writer hold must end cleanly");
    }

    let planned = match planner.plan(step, 2, generation) {
        Ok(planned) => planned,
        Err(error) => panic!("the summary must plan: {error:?}"),
    };
    let rerun = port.run(context, planned, RecordingOwner::new()).await;
    assert!(
        rerun.is_ok(),
        "a dropped read must not leave the summary binding claimed: {:?}",
        rerun.err()
    );
    if let Err(error) = threaded.gateway.close().await {
        panic!("the gateway must close cleanly: {error}");
    }
}
