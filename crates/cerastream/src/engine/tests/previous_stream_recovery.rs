use std::fs;
use std::os::unix::fs::symlink;
use std::sync::mpsc;
use std::time::Instant;

use cerastream_ipc::{messages::PreviousStream, HandshakeConfig};
use rustix::fs::{mknodat, FileType, Mode, CWD};
use tokio::sync::oneshot;

use super::*;
use crate::stream_history::{read_record, spawn_reader, READ_BUDGET};

const BUDGET: Duration = Duration::from_secs(5);
const OTHER_INSTANCE: &str = "b44641cc-1709-4c46-a523-154de9f87148";
const STREAM: &str = "08359e22-118b-47cc-860c-8535c31faeed";

fn previous_record() -> Value {
    json!({
        "instance_id":OTHER_INSTANCE,
        "stream_id":STREAM,
        "cause":"operator","end":{"outcome":"released","live_ms":1550}
    })
}

#[tokio::test]
async fn e6_unavailable_or_invalid_startup_history_never_breaks_hello() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("last-stream.json");
    let mut record = previous_record();
    assert_eq!(read_record(&path).unwrap(), None);
    for invalid in [
        format!("{record}{}", " ".repeat(4096)),
        r#"{"instance_id":"#.into(),
        record.to_string().replace("operator", "unknown"),
        record.to_string().replace("released", "unknown"),
        record.to_string().replace(STREAM, "bad"),
        record.to_string().replace(OTHER_INSTANCE, "bad"),
    ] {
        fs::write(&path, invalid).unwrap();
        assert!(read_record(&path).is_err());
    }
    record["instance_id"] = json!(cerastream_ipc::instance_id());
    fs::write(&path, record.to_string()).unwrap();
    assert!(
        read_record(&path).unwrap().is_some(),
        "the file parser accepts structurally valid records; recovery owns identity"
    );
    let (current, reader) =
        spawn_reader(path.clone(), Instant::now() + BUDGET, read_record).unwrap();
    join_reader(reader).await;
    let current_server = serving_history(dir.path().join("current.sock"), current.resolve().await);
    let hello = hello_result(&current_server).await;
    assert!(hello.get("previous_stream").is_none(), "{hello}");
    fs::remove_file(&path).unwrap();
    mknodat(CWD, &path, FileType::Fifo, Mode::RUSR | Mode::WUSR, 0).unwrap();
    let fifo_path = path.clone();
    let (checked, result) = oneshot::channel();
    std::thread::spawn(move || checked.send(read_record(&fifo_path)).unwrap());
    assert!(timeout(READ_BUDGET, result)
        .await
        .unwrap()
        .unwrap()
        .is_err());
    fs::remove_file(&path).unwrap();
    symlink(dir.path().join("foreign"), &path).unwrap();
    assert!(read_record(&path).is_err());
    fs::remove_file(&path).unwrap();
    fs::write(&path, previous_record().to_string()).unwrap();
    let (expired, reader) = spawn_reader(path, Instant::now(), read_record).unwrap();
    join_reader(reader).await;
    let server = serving_history(dir.path().join("expired.sock"), expired.resolve().await);
    let hello = hello_result(&server).await;
    assert!(hello.get("previous_stream").is_none(), "{hello}");
}

#[tokio::test]
async fn timed_out_reader_does_not_delay_hello_or_change_the_next_connections_reply() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("last-stream.json");
    fs::write(&path, previous_record().to_string()).unwrap();
    let (began, started) = oneshot::channel();
    let (release, held) = mpsc::channel();
    let (history, reader) = spawn_reader(path, Instant::now() + READ_BUDGET, move |path| {
        began.send(()).unwrap();
        held.recv_timeout(BUDGET).unwrap();
        read_record(path)
    })
    .unwrap();
    timeout(BUDGET, started).await.unwrap().unwrap();
    let recovered = timeout(BUDGET, history.resolve())
        .await
        .expect("startup must give up on the held history read");
    let server = serving_history(dir.path().join("timed-out.sock"), recovered);
    let first = hello_result(&server).await;
    assert!(first.get("previous_stream").is_none(), "{first}");
    release.send(()).unwrap();
    join_reader(reader).await;
    let second = hello_result(&server).await;
    assert_eq!(second["instance_id"], first["instance_id"]);
    assert!(second.get("previous_stream").is_none(), "{second}");
}

#[tokio::test]
async fn first_hello_includes_history_recovered_within_the_startup_budget() {
    use std::future::{poll_fn, Future};
    use std::task::Poll;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("last-stream.json");
    let record = previous_record();
    fs::write(&path, record.to_string()).unwrap();
    let (release, held) = mpsc::channel();
    let (history, reader) = spawn_reader(path, Instant::now() + BUDGET, move |path| {
        held.recv_timeout(BUDGET).unwrap();
        read_record(path)
    })
    .unwrap();
    let mut startup = std::pin::pin!(async {
        serving_history(dir.path().join("startup.sock"), history.resolve().await)
    });
    assert!(
        poll_fn(|cx| Poll::Ready(startup.as_mut().poll(cx).is_pending())).await,
        "startup must use its remaining budget before constructing the server"
    );
    release.send(()).unwrap();
    let server = timeout(BUDGET, startup).await.unwrap();
    for _ in 0..2 {
        assert_eq!(hello_result(&server).await["previous_stream"], record);
    }
    join_reader(reader).await;
}

fn serving_history(socket: PathBuf, previous_stream: Option<PreviousStream>) -> Server {
    let eng = Arc::new(Engine::new(Config::default(), HardwareKind::Generic));
    let server = IpcServer::new(
        eng,
        HandshakeConfig {
            previous_stream,
            ..HandshakeConfig::default()
        },
    );
    Server {
        task: tokio::spawn(server.serve(bind_at(&socket).unwrap())),
        path: socket,
    }
}

async fn hello_result(server: &Server) -> Value {
    timeout(READ_BUDGET, async {
        let mut peer = Peer::connect(server).await;
        let result = peer
            .call(
                "hello",
                json!({"protocol":"cerastream-ipc/1","client":"history-test"}),
            )
            .await["result"]
            .clone();
        assert_eq!(result["instance_id"], json!(cerastream_ipc::instance_id()));
        result
    })
    .await
    .expect("history read delayed serving hello")
}

async fn join_reader(reader: std::thread::JoinHandle<()>) {
    timeout(BUDGET, async {
        while !reader.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("released history read must finish");
    reader.join().unwrap();
}
