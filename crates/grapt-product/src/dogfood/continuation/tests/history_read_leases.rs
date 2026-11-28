//! A saturated reader pool never fails a committed write's acknowledgment,
//! never parks the async runtime, and no reader lease spans a history walk.
use super::long_session;
use super::read_isolation::{get, service};
use crate::dogfood::ServerApplication;
use grapt_store::read_pool::{ReadLease, ReadPool, READ_CAPACITY};
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

fn pool(app: &ServerApplication) -> Result<ReadPool, String> {
    app.inbox
        .lock()
        .map_err(|_| "inbox mutex poisoned")?
        .store()
        .read_pool()
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "file reader pool absent".to_owned())
}

/// Take every reader without waiting; `None` when one was already in use.
fn every_reader(pool: &ReadPool) -> Option<Vec<ReadLease>> {
    (0..READ_CAPACITY)
        .map(|_| pool.checkout_within(|| Duration::ZERO).ok())
        .collect()
}

#[test]
fn fork_and_create_acknowledgments_do_not_need_a_free_reader() -> Result<(), String> {
    let (fixture, app, _driver) = long_session("ack-without-reader")?;
    let held = every_reader(&pool(&app)?).ok_or("pool was not idle")?;
    let forked = app
        .fork_session_request(
            fixture.session.clone(),
            crate::dogfood::decode(json!({})).map_err(|error| format!("{error:?}"))?,
        )
        .map_err(|error| format!("fork failed with every reader held: {error:?}"));
    let record = app.get_record(&fixture.session)?;
    let created = app
        .session_response(&record)
        .map_err(|error| format!("acknowledgment failed with every reader held: {error:?}"));
    drop(held);
    forked?;
    created?;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn pending_list_waits_for_a_reader_without_parking_the_runtime() -> Result<(), String> {
    let (fixture, app, _driver) = long_session("pending-reader-wait")?;
    let held = every_reader(&pool(&app)?).ok_or("pool was not idle")?;
    let host = grapt_api::PreparedApiHost::new(
        crate::compose_host::bind_loopback()
            .await
            .map_err(|error| error.to_string())?,
        service(&app)?,
        crate::compose_host::host_limits().map_err(|error| error.to_string())?,
        Arc::new(grapt_api::TokioDeadlineDriver),
    )
    .map_err(|error| error.to_string())?
    .start();
    let address = host.ready().observed_address();
    let ticked = Arc::new(AtomicBool::new(false));
    let observed = Arc::clone(&ticked);
    let (_never, quiet) = mpsc::sync_channel::<()>(1);
    // Judged off the runtime, so a parked runtime cannot hide its own stall.
    let watcher = std::thread::spawn(move || {
        let _waited = quiet.recv_timeout(Duration::from_millis(300));
        observed.load(Ordering::Acquire)
    });
    let timer = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        ticked.store(true, Ordering::Release);
    });
    let path = format!("/api/session/{}/pending", fixture.session);
    let response = tokio::time::timeout(Duration::from_secs(3), get(address, &path)).await;
    timer.await.map_err(|error| error.to_string())?;
    let responsive = watcher.join().map_err(|_| "watcher panicked")?;
    drop(held);
    host.stop().await;
    assert!(
        responsive,
        "the pending route parked the runtime on a reader"
    );
    let response = response.map_err(|_| "the pending route outlived its read deadline")??;
    assert!(
        response.starts_with("HTTP/1.1 503 "),
        "a busy pool was not a retryable refusal: {response}"
    );
    Ok(())
}

#[test]
fn a_history_walk_holds_no_reader_while_its_consumer_runs() -> Result<(), String> {
    let (fixture, app, _driver) = long_session("history-walk-lease")?;
    let pool = pool(&app)?;
    let mut rows = 0usize;
    let mut leased_rows = 0usize;
    app.visit_history_rows(&fixture.session, |_| {
        rows += 1;
        match every_reader(&pool) {
            Some(leases) => leases
                .into_iter()
                .try_for_each(ReadLease::finish)
                .map_err(|error| error.to_string())?,
            None => leased_rows += 1,
        }
        Ok(())
    })?;
    assert!(rows > 0, "the walk visited no rows");
    assert_eq!(leased_rows, 0, "a reader stayed leased across the walk");
    Ok(())
}
