//! `ogr-edge mcp-shim -- <server command>`: what a wrapped MCP registration
//! runs. It asks Edge whether the server may start, then relays the stdio
//! JSON-RPC stream, sending each `tools/call` and its answer through the
//! gateway's guardrails. A call that cannot be inspected does not run.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ogr_edge_proto::{McpInspect, McpVerdict};
use serde_json::{Value, json};
use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWriteExt as _, BufReader,
};
use tokio::sync::mpsc;

use crate::mcpipc::{self, MAX_MESSAGE, Request};

struct Pending {
    tool: String,
    arguments: Value,
    call_id: String,
    started: Instant,
}

#[derive(Default)]
struct State {
    calls: HashMap<String, Pending>,
    lists: std::collections::HashSet<String>,
}

pub async fn run(app: String, name: String, command: Vec<String>) -> i32 {
    let start = Request::Start {
        app: app.clone(),
        name: name.clone(),
        command: command.clone(),
    };
    // The daemon may be restarting.
    let mut verdict = mcpipc::ask(&start).await;
    for _ in 0..10 {
        if verdict.is_ok() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        verdict = mcpipc::ask(&start).await;
    }
    let v = verdict.unwrap_or_else(|e| McpVerdict {
        allow: false,
        reason: format!("{e:#}; the MCP server was not started"),
        replace: None,
    });
    if !v.allow {
        return refuse(&v.reason).await;
    }
    let Some((program, args)) = command.split_first() else {
        return refuse("no server command").await;
    };
    let mut child = match tokio::process::Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("ogr-edge: cannot start {program}: {e}");
            return 127;
        }
    };
    let mut to_server = child.stdin.take().expect("piped");
    let from_server = child.stdout.take().expect("piped");
    let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(64);
    let (srv_tx, mut srv_rx) = mpsc::channel::<Vec<u8>>(64);
    let state = Arc::new(Mutex::new(State::default()));
    let ctx = Arc::new(Ctx {
        app,
        name,
        command,
        state,
        out: out_tx,
        server: Mutex::new(Some(srv_tx)),
    });

    // One writer per direction keeps lines whole.
    let client_writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(line) = out_rx.recv().await {
            if stdout.write_all(&line).await.is_err() || stdout.flush().await.is_err() {
                break;
            }
        }
    });
    let server_writer = tokio::spawn(async move {
        while let Some(line) = srv_rx.recv().await {
            if to_server.write_all(&line).await.is_err() {
                break;
            }
        }
        // stdin closed: the server sees EOF.
    });

    let c = ctx.clone();
    let from_client = tokio::spawn(async move {
        lines(tokio::io::stdin(), |l| c.clone().from_client(l)).await;
        // The app is gone: the server gets EOF and exits.
        c.server.lock().unwrap().take();
    });
    let c = ctx.clone();
    lines(from_server, move |l| c.clone().from_server(l)).await;
    from_client.abort();
    drop(ctx);
    let _ = server_writer.await;
    let _ = client_writer.await;
    match tokio::time::timeout(std::time::Duration::from_secs(5), child.wait()).await {
        Ok(Ok(s)) => s.code().unwrap_or(1),
        _ => {
            let _ = child.kill().await;
            1
        }
    }
}

/// Read newline-delimited messages, bounded in size.
async fn lines<R, F, Fut>(r: R, mut f: F)
where
    R: AsyncRead + Unpin,
    F: FnMut(Vec<u8>) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut r = BufReader::new(r);
    loop {
        let mut line = Vec::new();
        match (&mut r)
            .take(MAX_MESSAGE as u64)
            .read_until(b'\n', &mut line)
            .await
        {
            Ok(0) | Err(_) => return,
            Ok(_) => f(line).await,
        }
    }
}

struct Ctx {
    app: String,
    name: String,
    command: Vec<String>,
    state: Arc<Mutex<State>>,
    out: mpsc::Sender<Vec<u8>>,
    server: Mutex<Option<mpsc::Sender<Vec<u8>>>>,
}

fn encode(v: &Value) -> Vec<u8> {
    let mut b = serde_json::to_vec(v).unwrap_or_default();
    b.push(b'\n');
    b
}

/// What the app sees for a refused call: a tool error it can show the model.
fn refused(id: &Value, reason: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": {
        "content": [{"type": "text", "text": reason}], "isError": true}})
}

impl Ctx {
    async fn to_server(&self, line: Vec<u8>) {
        let tx = self.server.lock().unwrap().clone();
        if let Some(tx) = tx {
            let _ = tx.send(line).await;
        }
    }

    async fn from_client(self: Arc<Self>, line: Vec<u8>) {
        let Ok(mut msg) = serde_json::from_slice::<Value>(&line) else {
            self.to_server(line).await;
            return;
        };
        if msg.is_array() {
            // Batches could carry calls past inspection; MCP no longer has them.
            let err = json!({"jsonrpc": "2.0", "id": null,
                "error": {"code": -32600, "message": "batches are not supported"}});
            let _ = self.out.send(encode(&err)).await;
            return;
        }
        let id = msg.get("id").cloned().filter(|i| !i.is_null());
        match (msg["method"].as_str(), id) {
            (Some("tools/list"), Some(id)) => {
                self.state.lock().unwrap().lists.insert(id.to_string());
            }
            (Some("tools/call"), Some(id)) => {
                let tool = msg["params"]["name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                let arguments = msg["params"]["arguments"].clone();
                let call_id = uuid::Uuid::new_v4().to_string();
                let v = self.inspect(&tool, &arguments, None, &call_id, 0).await;
                if !v.allow {
                    let _ = self.out.send(encode(&refused(&id, &v.reason))).await;
                    return;
                }
                if let Some(args) = v.replace {
                    msg["params"]["arguments"] = args;
                }
                self.state.lock().unwrap().calls.insert(
                    id.to_string(),
                    Pending {
                        tool,
                        arguments: msg["params"]["arguments"].clone(),
                        call_id,
                        started: Instant::now(),
                    },
                );
            }
            _ => {}
        }
        // Re-encoded: the server reads exactly what was inspected.
        self.to_server(encode(&msg)).await;
    }

    async fn from_server(self: Arc<Self>, line: Vec<u8>) {
        let Ok(mut msg) = serde_json::from_slice::<Value>(&line) else {
            let _ = self.out.send(line).await;
            return;
        };
        let is_answer = msg.get("result").is_some() || msg.get("error").is_some();
        let id = msg.get("id").map(Value::to_string);
        let (call, listed) = match (&id, is_answer) {
            (Some(id), true) => {
                let mut st = self.state.lock().unwrap();
                (st.calls.remove(id), st.lists.remove(id))
            }
            _ => (None, false),
        };
        if listed && let Some(tools) = msg["result"]["tools"].as_array() {
            let names = tools
                .iter()
                .filter_map(|t| t["name"].as_str().map(String::from))
                .collect();
            let req = Request::Tools {
                command: self.command.clone(),
                tools: names,
            };
            tokio::spawn(async move {
                let _ = mcpipc::ask::<serde_json::Value>(&req).await;
            });
        }
        if let Some(p) = call {
            let result = msg
                .get("result")
                .cloned()
                .unwrap_or_else(|| json!({"isError": true, "error": msg["error"]}));
            let ms = p.started.elapsed().as_millis() as u64;
            let v = self
                .inspect(&p.tool, &p.arguments, Some(result), &p.call_id, ms)
                .await;
            if !v.allow {
                msg = refused(&msg["id"], &v.reason);
            } else if let Some(r) = v.replace {
                msg["result"] = r;
            }
            let _ = self.out.send(encode(&msg)).await;
            return;
        }
        let _ = self.out.send(line).await;
    }

    async fn inspect(
        &self,
        tool: &str,
        arguments: &Value,
        result: Option<Value>,
        call_id: &str,
        latency_ms: u64,
    ) -> McpVerdict {
        let req = Request::Inspect {
            command: self.command.clone(),
            call: McpInspect {
                server: self.name.clone(),
                server_key: String::new(),
                app: self.app.clone(),
                tool: tool.into(),
                arguments: arguments.clone(),
                result,
                call_id: call_id.into(),
                latency_ms,
            },
        };
        mcpipc::ask(&req).await.unwrap_or_else(|e| McpVerdict {
            allow: false,
            reason: format!("{e:#}; the call was not run"),
            replace: None,
        })
    }
}

/// Stand in for a server that may not run: answer every request with the
/// reason, so the app shows it, then stop.
async fn refuse(reason: &str) -> i32 {
    eprintln!("ogr-edge: {reason}");
    let mut stdout = tokio::io::stdout();
    let mut r = BufReader::new(tokio::io::stdin());
    loop {
        let mut line = Vec::new();
        match (&mut r)
            .take(MAX_MESSAGE as u64)
            .read_until(b'\n', &mut line)
            .await
        {
            Ok(0) | Err(_) => return 1,
            Ok(_) => {}
        }
        let Ok(msg) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        if let Some(id) = msg.get("id").filter(|i| !i.is_null()) {
            let err = json!({"jsonrpc": "2.0", "id": id,
                "error": {"code": -32001, "message": reason}});
            let _ = stdout.write_all(&encode(&err)).await;
            let _ = stdout.flush().await;
            return 1;
        }
    }
}
