//! An attached Session holds a window lease for exactly as long as it stays
//! attached, so the service can stop a turn its ACP client left behind.
use super::event_stream::session_scripts;
use super::*;
use serde_json::json;
use std::time::Duration;
use tokio::io::{AsyncReadExt, DuplexStream};

const WINDOW: &str = "GET /api/event?session=ses_1";
/// A request the test sends itself once the client should hold no window.
const SENTINEL: &str = "/fixture/windows-released";
const BOUND: Duration = Duration::from_secs(10);

type Server = tokio::task::JoinHandle<TestResult<Vec<String>>>;
type Acp = tokio::task::JoinHandle<Result<(), AcpConnectionError>>;

#[tokio::test]
async fn acp_holds_a_session_window_until_the_session_closes() -> TestResult {
    let root = Scratch::new("acp-window-close")?;
    let (endpoint, server, task, mut input, mut output) =
        start(&root, Some(close_scripts())).await?;
    let close =
        json!({"jsonrpc":"2.0","id":3,"method":"session/close","params":{"sessionId":"ses_1"}});
    write_rpc(&mut input, close).await?;
    tokio::time::timeout(BOUND, read_rpc_response(&mut output, 3)).await??;
    let requests = released(&endpoint, server).await?;
    assert!(requests.contains(&WINDOW.to_owned()), "{requests:?}");
    drop(input);
    tokio::time::timeout(BOUND, task).await???;
    Ok(())
}

#[tokio::test]
async fn acp_releases_every_window_when_the_connection_ends() -> TestResult {
    let root = Scratch::new("acp-window-eof")?;
    let (endpoint, server, task, input, _output) = start(&root, Some(Vec::new())).await?;
    drop(input);
    tokio::time::timeout(BOUND, task).await???;
    let requests = released(&endpoint, server).await?;
    assert!(requests.contains(&WINDOW.to_owned()), "{requests:?}");
    Ok(())
}

#[tokio::test]
async fn acp_without_an_attached_session_holds_no_window() -> TestResult {
    let root = Scratch::new("acp-window-idle")?;
    let (endpoint, server, task, input, _output) = start(&root, None).await?;
    drop(input);
    tokio::time::timeout(BOUND, task).await???;
    let requests = released(&endpoint, server).await?;
    assert_eq!(requests, [format!("GET {SENTINEL}")]);
    Ok(())
}

/// Ask the server, after everything the client did, to confirm that every
/// window it opened has closed; then return what it served.
async fn released(endpoint: &str, server: Server) -> TestResult<Vec<String>> {
    let address = endpoint.trim_start_matches("http://");
    let mut stream = tokio::net::TcpStream::connect(address).await?;
    let request =
        format!("GET {SENTINEL} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await?;
    let mut reply = String::new();
    tokio::time::timeout(BOUND, stream.read_to_string(&mut reply)).await??;
    let served = tokio::time::timeout(BOUND, server).await???;
    if !reply.starts_with("HTTP/1.1 204") {
        return Err(format!("the window check was not answered: {reply:?}").into());
    }
    Ok(served
        .into_iter()
        .filter(|request| !request.contains("/api/session"))
        .collect())
}

/// What `session/close` asks of the service before it releases the window.
fn close_scripts() -> Vec<Script> {
    vec![Script::status("POST", "/api/session/ses_1/interrupt", 204)]
}

/// Serve ACP and initialize it; with `attached`, also create `ses_1` and
/// script what the test does with it.
async fn start(
    root: &Scratch,
    attached: Option<Vec<Script>>,
) -> TestResult<(String, Server, Acp, DuplexStream, BufReader<DuplexStream>)> {
    let cwd = root.path().to_string_lossy().replace('\\', "/");
    let attach = attached.is_some();
    let mut scripts = Vec::new();
    if let Some(after) = attached {
        scripts.extend(session_scripts(&cwd));
        scripts.extend(after);
    }
    scripts.push(Script::status("GET", SENTINEL, 204).require_windows_closed());
    let (endpoint, server) = spawn_server(scripts).await?;
    let (agent_input, mut input) = tokio::io::duplex(65_536);
    let (agent_output, client_output) = tokio::io::duplex(65_536);
    let (client, limits) = (client(&endpoint)?, CliLimits::production());
    let task = tokio::spawn(serve_acp(
        client,
        agent_input,
        agent_output,
        tokio::io::sink(),
        limits,
    ));
    let mut output = BufReader::new(client_output);
    let initialize = json!({"jsonrpc":"2.0","id":1,"method":"initialize",
        "params":{"protocolVersion":1,"clientCapabilities":{},"clientInfo":{"name":"fixture","version":"1"}}});
    write_rpc(&mut input, initialize).await?;
    tokio::time::timeout(BOUND, read_rpc_response(&mut output, 1)).await??;
    if attach {
        let new = json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":cwd,"mcpServers":[]}});
        write_rpc(&mut input, new).await?;
        let created = tokio::time::timeout(BOUND, read_rpc_response(&mut output, 2)).await??;
        if created["result"]["sessionId"] != "ses_1" {
            return Err(format!("session/new did not attach ses_1: {created}").into());
        }
    }
    Ok((endpoint, server, task, input, output))
}
