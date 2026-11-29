use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// A holder that keeps its window until it is aborted.
fn idle(_lease: watch::Sender<Lease>) -> JoinHandle<()> {
    tokio::spawn(std::future::pending())
}

#[tokio::test]
async fn a_failed_attach_never_releases_a_window_a_later_attach_installed() -> TestResult {
    let (windows, session) = (Windows::default(), "ses_window".parse::<SessionId>()?);
    let stale = windows.hold_with(&session, idle);
    windows.release(&session);
    let live = windows.hold_with(&session, idle);
    windows.release_claim(&session, stale.generation);
    assert!(live.fresh && windows.holds(&session, live.generation));
    Ok(())
}

#[tokio::test]
async fn an_attach_whose_window_was_closed_finds_nothing_to_publish() -> TestResult {
    let (windows, session) = (Windows::default(), "ses_window".parse::<SessionId>()?);
    let closed = windows.hold_with(&session, idle);
    windows.release(&session);
    assert!(!windows.holds(&session, closed.generation));
    let reattached = windows.hold_with(&session, idle);
    assert!(!windows.holds(&session, closed.generation));
    assert!(windows.holds(&session, reattached.generation));
    Ok(())
}
