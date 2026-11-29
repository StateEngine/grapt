//! A closed ACP connection stops only the turns it leaves running.
use super::event_stream::{connected, durable, frame, session_scripts};
use super::*;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, DuplexStream};
use tokio::sync::Notify;

const INTERRUPT: &str = "/api/session/ses_1/interrupt";
const BOUND: Duration = Duration::from_secs(10);

type Server = tokio::task::JoinHandle<TestResult<Vec<String>>>;
type Acp = tokio::task::JoinHandle<Result<(), AcpConnectionError>>;
type Output = BufReader<DuplexStream>;

/// A turn admitted as `inp_1` whose stream opens with `exe_1` started, then
/// `text`, then `later` once the test releases it.
fn running(later: Option<(&Arc<Notify>, &str)>) -> Vec<Script> {
    let promoted = json!({"sessionID":"ses_1","inputID":"inp_1"});
    let started = json!({"sessionID":"ses_1","executionID":"exe_1"});
    let stream = connected()
        + &durable("session.input.promoted", 1, 1, promoted)
        + &durable("session.execution.started", 2, 1, started)
        + &text();
    let stream = Script::sse_chunks_open("/api/event", vec![stream]);
    let stream = match later {
        Some((release, frame)) => stream.defer_sse(Arc::clone(release), frame.to_owned()),
        None => stream,
    };
    let history = "/api/session/ses_1/message?order=desc&limit=50";
    vec![
        stream,
        Script::json(
            "POST",
            "/api/session/ses_1/prompt",
            200,
            r#"{"data":{"id":"inp_1"}}"#,
        ),
        Script::json("GET", history, 200, r#"{"data":[]}"#),
    ]
}

fn text() -> String {
    frame(
        &json!({"type":"session.text.delta","id":"evt_text","created":1.0,
        "data":{"sessionID":"ses_1","assistantMessageID":"msg_1","ordinal":0,"delta":"working"}}),
    )
}

/// The stop names the owned execution, not just its Session.
fn scoped_stop(status: u16) -> Script {
    Script::status("POST", INTERRUPT, status).expect_json(json!({"executionID":"exe_1"}))
}

#[tokio::test]
async fn acp_stdin_close_mid_turn_stops_the_running_execution() -> TestResult {
    let root = Scratch::new("acp-close-mid-turn")?;
    let mut scripts = running(None);
    scripts.push(scoped_stop(204));
    let (server, task, mut input, mut output) = attach(&root, scripts, discard()).await?;
    prompt(&mut input).await?;
    await_text(&mut output).await?;
    drop(input);
    tokio::time::timeout(BOUND, task).await???;
    let requests = served(server).await?;
    assert_eq!(requests.last(), Some(&format!("POST {INTERRUPT}")));
    Ok(())
}

#[tokio::test]
async fn acp_stdin_close_while_idle_interrupts_nothing() -> TestResult {
    let root = Scratch::new("acp-close-idle")?;
    let stop = vec![Script::status("POST", INTERRUPT, 204)];
    let (mut server, task, input, _output) = attach(&root, stop, discard()).await?;
    drop(input);
    tokio::time::timeout(BOUND, task).await???;
    // The unused interrupt script keeps the server open; a sent interrupt
    // would consume it and let the server finish.
    let idle = tokio::time::timeout(Duration::from_millis(200), &mut server).await;
    server.abort();
    assert!(idle.is_err(), "an idle close sent an interrupt: {idle:?}");
    Ok(())
}

#[tokio::test]
async fn acp_keeps_a_turn_whose_prompt_failed_after_admission() -> TestResult {
    let root = Scratch::new("acp-close-decode-fault")?;
    let release = Arc::new(Notify::new());
    let mut scripts = running(Some((
        &release,
        "event: message\r\ndata: {malformed\r\n\r\n",
    )));
    scripts.push(scoped_stop(204));
    let (server, task, mut input, mut output) = attach(&root, scripts, discard()).await?;
    prompt(&mut input).await?;
    await_text(&mut output).await?;
    release.notify_one();
    let failed = tokio::time::timeout(BOUND, read_rpc_response(&mut output, 3)).await??;
    assert!(failed.get("error").is_some(), "{failed}");
    drop(input);
    tokio::time::timeout(BOUND, task).await???;
    served(server).await?;
    Ok(())
}

#[tokio::test]
async fn acp_reports_a_failed_stop_on_stderr_after_stdout_broke() -> TestResult {
    let root = Scratch::new("acp-close-broken-stdout")?;
    let mut scripts = running(None);
    scripts.push(scoped_stop(503));
    let (stderr, mut diagnostics) = tokio::io::duplex(65_536);
    let (server, task, mut input, mut output) = attach(&root, scripts, stderr).await?;
    prompt(&mut input).await?;
    await_text(&mut output).await?;
    drop(output);
    // Its reply cannot be written, which ends the connection.
    write_rpc(
        &mut input,
        json!({"jsonrpc":"2.0","id":4,"method":"fixture/unknown"}),
    )
    .await?;
    let _ended = tokio::time::timeout(BOUND, task).await??;
    served(server).await?;
    let mut reported = String::new();
    tokio::time::timeout(BOUND, diagnostics.read_to_string(&mut reported)).await??;
    assert!(
        reported.contains("stopping session ses_1 failed"),
        "{reported}"
    );
    Ok(())
}

fn discard() -> DuplexStream {
    tokio::io::duplex(1).0
}

async fn prompt(input: &mut DuplexStream) -> TestResult {
    let prompt = json!({"jsonrpc":"2.0","id":3,"method":"session/prompt",
        "params":{"sessionId":"ses_1","prompt":[{"type":"text","text":"hello"}]}});
    write_rpc(input, prompt).await
}

async fn await_text(output: &mut Output) -> TestResult {
    let mut line = String::new();
    while !line.contains("agent_message_chunk") {
        line.clear();
        if tokio::time::timeout(BOUND, output.read_line(&mut line)).await?? == 0 {
            return Err("ACP output closed before the turn produced text".into());
        }
    }
    Ok(())
}

async fn served(server: Server) -> TestResult<Vec<String>> {
    tokio::time::timeout(BOUND, server)
        .await
        .map_err(|_| "the owned turn was never stopped")??
}

/// Serve ACP with `scripts` after `ses_1`'s creation, and attach it.
async fn attach(
    root: &Scratch,
    scripts: Vec<Script>,
    stderr: DuplexStream,
) -> TestResult<(Server, Acp, DuplexStream, Output)> {
    let cwd = root.path().to_string_lossy().replace('\\', "/");
    let mut all = session_scripts(&cwd);
    all.extend(scripts);
    let (endpoint, server) = spawn_server(all).await?;
    let (agent_input, mut input) = tokio::io::duplex(65_536);
    let (agent_output, client_output) = tokio::io::duplex(65_536);
    let (endpoint, limits) = (client(&endpoint)?, CliLimits::production());
    let task = tokio::spawn(serve_acp(
        endpoint,
        agent_input,
        agent_output,
        stderr,
        limits,
    ));
    let mut output = BufReader::new(client_output);
    let initialize = json!({"jsonrpc":"2.0","id":1,"method":"initialize",
        "params":{"protocolVersion":1,"clientCapabilities":{},"clientInfo":{"name":"fixture","version":"1"}}});
    write_rpc(&mut input, initialize).await?;
    read_rpc_response(&mut output, 1).await?;
    let new =
        json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":cwd,"mcpServers":[]}});
    write_rpc(&mut input, new).await?;
    let created = read_rpc_response(&mut output, 2).await?;
    if created["result"]["sessionId"] != "ses_1" {
        return Err(format!("session/new did not attach ses_1: {created}").into());
    }
    Ok((server, task, input, output))
}
