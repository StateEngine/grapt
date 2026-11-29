//! A closed ACP connection interrupts only the turns it leaves running.
use super::event_stream::{connected, durable, frame, session_scripts};
use super::*;
use serde_json::json;
use std::time::Duration;

const INTERRUPT: &str = "POST /api/session/ses_1/interrupt";
const BOUND: Duration = Duration::from_secs(10);
const ADMITTED: &str = r#"{"data":{"id":"inp_1"}}"#;
const HISTORY: &str = "/api/session/ses_1/message?order=desc&limit=50";

type Server = tokio::task::JoinHandle<TestResult<Vec<String>>>;
type Acp = tokio::task::JoinHandle<Result<(), AcpConnectionError>>;
type Output = BufReader<tokio::io::DuplexStream>;

#[tokio::test]
async fn acp_stdin_close_mid_turn_interrupts_the_running_turn() -> TestResult {
    let root = Scratch::new("acp-close-mid-turn")?;
    let promoted = json!({"sessionID":"ses_1","inputID":"inp_1"});
    let text = json!({"type":"session.text.delta","id":"evt_text","created":1.0,
        "data":{"sessionID":"ses_1","assistantMessageID":"msg_1","ordinal":0,"delta":"working"}});
    let stream = connected() + &durable("session.input.promoted", 1, 1, promoted) + &frame(&text);
    let (server, task, mut input, mut output) = attach(&root, |scripts| {
        scripts.extend([
            Script::sse_chunks_open("/api/event", vec![stream]),
            Script::json("POST", "/api/session/ses_1/prompt", 200, ADMITTED),
            Script::json("GET", HISTORY, 200, r#"{"data":[]}"#),
        ]);
    })
    .await?;
    let prompt = json!({"jsonrpc":"2.0","id":3,"method":"session/prompt",
        "params":{"sessionId":"ses_1","prompt":[{"type":"text","text":"hello"}]}});
    write_rpc(&mut input, prompt).await?;
    let mut line = String::new();
    while !line.contains("agent_message_chunk") {
        line.clear();
        if output.read_line(&mut line).await? == 0 {
            return Err("ACP output closed before the turn produced text".into());
        }
    }
    drop(input);
    tokio::time::timeout(BOUND, task).await???;
    let requests = tokio::time::timeout(BOUND, server)
        .await
        .map_err(|_| "the abandoned turn was never interrupted")???;
    assert_eq!(requests.last().map(String::as_str), Some(INTERRUPT));
    Ok(())
}

#[tokio::test]
async fn acp_stdin_close_while_idle_interrupts_nothing() -> TestResult {
    let root = Scratch::new("acp-close-idle")?;
    let (mut server, task, input, _output) = attach(&root, |_| {}).await?;
    drop(input);
    tokio::time::timeout(BOUND, task).await???;
    // The unused interrupt script keeps the server open; a sent interrupt
    // would consume it and let the server finish.
    let idle = tokio::time::timeout(Duration::from_millis(200), &mut server).await;
    server.abort();
    assert!(idle.is_err(), "an idle close sent an interrupt: {idle:?}");
    Ok(())
}

/// Serve ACP against `ses_1` with one interrupt scripted, after `turn` adds
/// its own scripts, and attach the session.
async fn attach(
    root: &Scratch,
    turn: impl FnOnce(&mut Vec<Script>),
) -> TestResult<(Server, Acp, tokio::io::DuplexStream, Output)> {
    let cwd = root.path().to_string_lossy().replace('\\', "/");
    let mut scripts = session_scripts(&cwd);
    scripts.push(Script::status("POST", "/api/session/ses_1/interrupt", 204));
    turn(&mut scripts);
    let (endpoint, server) = spawn_server(scripts).await?;
    let (agent_input, mut input) = tokio::io::duplex(65_536);
    let (agent_output, client_output) = tokio::io::duplex(65_536);
    let (endpoint, sink) = (client(&endpoint)?, tokio::io::sink());
    let limits = CliLimits::production();
    let task = tokio::spawn(serve_acp(endpoint, agent_input, agent_output, sink, limits));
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
