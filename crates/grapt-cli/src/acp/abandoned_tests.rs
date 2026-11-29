use super::*;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Debug)]
struct FixedClock;
impl grapt_types::ClockAuthority for FixedClock {
    fn now(&self) -> grapt_types::Timestamp {
        grapt_types::Timestamp::from_millis(1)
    }
}

/// A service that never answers a stop for `ses_stalled` and accepts every
/// other, reporting each accepted request head.
async fn stalling_service(
) -> Result<(String, tokio::sync::mpsc::Receiver<String>), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let (seen, accepted) = tokio::sync::mpsc::channel(8);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut head = vec![0; 4096];
                let read = stream.read(&mut head).await.unwrap_or(0);
                let request = String::from_utf8_lossy(head.get(..read).unwrap_or_default());
                if request.contains("ses_stalled") {
                    return std::future::pending::<()>().await;
                }
                let reply = b"HTTP/1.1 204 No Content\r\ncontent-length: 0\r\n\r\n";
                if stream.write_all(reply).await.is_ok() {
                    let _seen = seen.send(request.into_owned()).await;
                }
            });
        }
    });
    Ok((endpoint, accepted))
}

#[tokio::test]
async fn one_stalled_stop_neither_starves_another_nor_goes_unreported(
) -> Result<(), Box<dyn std::error::Error>> {
    let (endpoint, mut accepted) = stalling_service().await?;
    let client = ApiClient::loopback_testkit(
        crate::ClientEndpoint::loopback_testkit(&endpoint)?,
        crate::CliLimits::production(),
    )?;
    let (sink, mut stderr) = tokio::io::duplex(8192);
    let diagnostics = DiagnosticOutput::start(
        sink,
        super::super::timing::AcpTiming::bounded(Arc::new(FixedClock)),
    );
    let execution = ExecutionId::new("exe_other".to_owned()).ok_or("execution id")?;
    let turns = vec![
        ("ses_stalled".parse()?, None),
        ("ses_unstalled".parse()?, Some(execution)),
    ];
    stop(&client, &diagnostics, turns).await;
    let request = accepted.try_recv()?;
    assert!(request.starts_with("POST /api/session/ses_unstalled/interrupt"));
    assert!(
        request.contains(r#"{"executionID":"exe_other"}"#),
        "{request}"
    );
    diagnostics.finish(Duration::from_secs(1)).await;
    let mut reported = String::new();
    stderr.read_to_string(&mut reported).await?;
    assert!(
        reported.contains("session ses_stalled was not stopped within 5s"),
        "{reported}"
    );
    Ok(())
}
