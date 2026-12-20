//! Portable socket adapter for testing a separately installed client.
//! CER775_DRIVER is an absolute executable; its only argument is the socket.
//! Keep the owner open while testing cancellation from another connection.

use super::*;
use tokio::task::JoinSet;

pub(super) async fn run() {
    let (_engine, _, server) = setup();
    let Some(driver) = std::env::var_os("CER775_DRIVER") else {
        let mut owner = Peer::connect(&server).await;
        let id = owner.prepare().await;
        let mut cleanup = Peer::connect(&server).await;
        let caps = cleanup.call("get-capabilities", Value::Null).await;
        assert!(caps["result"]["features"]
            .as_array()
            .unwrap()
            .contains(&json!("attempt-scoped-start")));
        let wrong = json!({"attempt_id":"987fa037-ff9a-4dfa-b1e3-1c23ef05a6ca"});
        let refused = cleanup.call("cancel-start", wrong).await;
        assert_eq!(
            refused["error"]["data"]["code"],
            "cerastream.state.not_owner"
        );
        let reply = cleanup.call("cancel-start", json!({"attempt_id":id})).await;
        assert_eq!(reply["result"], json!({"attempt_id":id}));
        let next = owner.prepare().await;
        println!("legacy Prepare {id}; fresh wrong Cancel {refused}; exact {reply}; next {next}");
        assert_ne!(next, id);
        return;
    };

    let driver = PathBuf::from(driver);
    assert!(driver.is_absolute(), "CER775_DRIVER must be absolute");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("peer.sock");
    let listener = bind_at(&path).unwrap();
    let mut child = tokio::task::spawn_blocking(move || {
        std::process::Command::new("timeout")
            .args(["-k", "2s", "30s"])
            .arg(driver)
            .arg(path)
            .status()
    });
    let mut sockets = JoinSet::new();
    let status = loop {
        tokio::select! {
            result = &mut child => break result.unwrap().unwrap(),
            incoming = listener.accept() => {
                let (client, _) = incoming.unwrap();
                sockets.spawn(relay(client, server.path.clone(), sockets.len()));
            }
        }
    };
    drop(listener);
    assert!(status.success(), "driver failed: {status}");
    let mut prepared = Vec::new();
    let mut cleaned = Vec::new();
    while let Some(task) = timeout(Duration::from_secs(5), sockets.join_next())
        .await
        .expect("driver left an open socket")
    {
        let (socket, trace) = task.unwrap();
        for (request, result) in trace {
            match request["method"].as_str().unwrap() {
                "prepare-start" if result["attempt_id"].is_string() => {
                    prepared.push((socket, result["attempt_id"].clone()));
                    if let Some(handle) = request["params"].get("prepare_handle") {
                        prepared.push((socket, handle.clone()));
                    }
                }
                "cancel-start" => {
                    assert_eq!(request["params"]["attempt_id"], result["attempt_id"]);
                    cleaned.push((socket, result["attempt_id"].clone()));
                }
                "fence-prepare" => {
                    assert_eq!(result["outcome"], "fenced");
                    assert_eq!(result["instance_id"], request["params"]["instance_id"]);
                    assert_eq!(
                        result["prepare_handle"],
                        request["params"]["prepare_handle"]
                    );
                    cleaned.push((socket, result["prepare_handle"].clone()));
                }
                _ => {}
            }
        }
    }
    assert!(
        prepared
            .iter()
            .any(|(a, key)| cleaned.iter().any(|(b, other)| a != b && key == other)),
        "expected real Prepare and fresh-socket cleanup traffic"
    );
}

/// Observe both directions independently, including a reply the client discards.
/// The adapter never supplies a result or rewrites a request.
async fn relay(client: UnixStream, path: PathBuf, socket: usize) -> (usize, Vec<(Value, Value)>) {
    let engine = UnixStream::connect(path).await.unwrap();
    let (client, mut to_client) = client.into_split();
    let (engine, mut to_engine) = engine.into_split();
    let mut requests = BufReader::new(client).lines();
    let mut replies = BufReader::new(engine).lines();
    let mut reading = true;
    let mut pending = std::collections::VecDeque::<Value>::new();
    let mut trace = Vec::new();
    loop {
        tokio::select! {
            line = requests.next_line(), if reading => {
                let Some(line) = line.unwrap() else {
                    reading = false;
                    to_engine.shutdown().await.unwrap();
                    continue;
                };
                let request: Value = serde_json::from_str(&line).unwrap();
                println!("peer[{socket}] -> {request}");
                pending.push_back(request);
                to_engine.write_all(format!("{line}\n").as_bytes()).await.unwrap();
            }
            line = replies.next_line() => {
                let Some(line) = line.unwrap() else { break };
                let reply: Value = serde_json::from_str(&line).unwrap();
                println!("peer[{socket}] <- {reply}");
                if let Some(id) = reply.get("id") {
                    let request = pending.pop_front().unwrap();
                    assert_eq!(*id, request["id"]);
                    if let Some(result) = reply.get("result") {
                        trace.push((request, result.clone()));
                    }
                }
                if let Err(error) = to_client.write_all(format!("{line}\n").as_bytes()).await {
                    assert!(matches!(error.kind(), std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset), "{error}");
                    break;
                }
            }
        }
    }
    (socket, trace)
}
