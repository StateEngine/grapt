//! The inbox through the store gateway: concurrent admissions and pooled
//! reads, refused writes, and close.
use grapt_inbox::{AdmitRequest, Inbox, InboxGatewayOwner, InboxProjector};
use grapt_store::gateway::{GatewayConfig, GatewayError, WriteFailure};
use grapt_store::{AggregateId, AppendInput, EventStore};
use grapt_types::{DeliveryMode, EventId, EventVersion, MessageId, SessionId};
use serde_json::json;
use std::path::PathBuf;
use std::time::Duration;

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Result<Self, std::io::Error> {
        let dir =
            std::env::temp_dir().join(format!("grapt-inbox-gw-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn started(
    scratch: &Scratch,
) -> Result<(InboxGatewayOwner, SessionId), Box<dyn std::error::Error>> {
    let session: SessionId = "ses_gateway".parse()?;
    let mut store = EventStore::open(&scratch.0.join("inbox.db"), "inbox-gateway-test")?;
    store.elect_writer(&AggregateId::Session(session.clone()))?;
    Ok((
        InboxGatewayOwner::start(store, GatewayConfig::default())?,
        session,
    ))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_admissions_and_pooled_reads_finish_and_survive_close() -> TestResult {
    let scratch = Scratch::new("concurrent")?;
    let (owner, session) = started(&scratch)?;
    let mut tasks = tokio::task::JoinSet::new();
    for n in 0..32 {
        let gateway = owner.handle();
        let admitted = session.clone();
        tasks.spawn(async move {
            let event: EventId = format!("evt_gw{n}").parse()?;
            let input: MessageId = format!("msg_gw{n}").parse()?;
            gateway
                .exclusive(move |inbox| {
                    inbox.admit(AdmitRequest {
                        event_id: &event,
                        session: &admitted,
                        input: &input,
                        text: "queued",
                        delivery: DeliveryMode::Queue,
                        resume: false,
                        created_ms: 1_786_060_800_000,
                    })
                })
                .await??;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
        });
        let gateway = owner.handle();
        let read = session.clone();
        tasks.spawn(async move {
            gateway
                .read(move |inbox| inbox.pending_inputs(&read))
                .await??;
            Ok(())
        });
    }
    tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(joined) = tasks.join_next().await {
            joined?.map_err(|e| e.to_string())?;
        }
        Ok::<_, Box<dyn std::error::Error>>(())
    })
    .await??;
    let read = session.clone();
    let through_gateway = owner
        .handle()
        .read(move |inbox| inbox.pending_inputs(&read))
        .await??;
    assert_eq!(through_gateway.len(), 32);

    // Read back from outside the writer: the owned inbox sees the same rows.
    let reopened = Inbox::new(owner.close().await?)?;
    assert_eq!(reopened.pending_inputs(&session)?, through_gateway);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_write_rolls_back_and_close_refuses_handles() -> TestResult {
    let scratch = Scratch::new("refused")?;
    let (owner, session) = started(&scratch)?;
    let gateway = owner.handle();
    let aggregate = AggregateId::Session(session.clone());
    let token_for = aggregate.clone();
    let writer = gateway
        .exclusive(move |inbox| inbox.store().fencing_token(&token_for))
        .await??;
    let event: EventId = "evt_refused".parse()?;
    let data = json!({
        "sessionID": session.as_str(),
        "inputID": "msg_refused",
        "input": { "type": "user", "data": { "text": "x" }, "delivery": "queue" },
    });
    let refused = gateway
        .write_full(move |tx| {
            let version = EventVersion::new(1).ok_or("version")?;
            let input = AppendInput {
                id: &event,
                aggregate,
                writer,
                kind_name: "session.input.admitted",
                version,
                created_ms: 1_786_060_800_000,
                data: &data,
            };
            EventStore::append_within(tx, input, &mut [&mut InboxProjector])
                .map_err(|e| e.to_string())?;
            Err::<(), String>("refused after the append".into())
        })
        .await;
    assert!(
        matches!(refused, Err(WriteFailure::Refused(_))),
        "{refused:?}"
    );
    let read = session.clone();
    assert!(gateway
        .read(move |inbox| inbox.pending_inputs(&read))
        .await??
        .is_empty());

    let store = owner.close().await?;
    let after = gateway
        .exclusive(|inbox| inbox.store().held_writers())
        .await;
    assert!(matches!(after, Err(GatewayError::Closed)), "{after:?}");
    assert!(Inbox::new(store)?.pending_inputs(&session)?.is_empty());
    Ok(())
}
