//! Round 9 (review F3): closing a connection that dispatched no Start takes no
//! engine lock.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream as StdStream;

use super::*;

/// A blocking client, so the test keeps its bound even while the server's only
/// worker is parked.
struct Blocking {
    stream: StdStream,
    read: BufReader<StdStream>,
    next: u64,
}

impl Blocking {
    fn connect(path: &std::path::Path) -> Self {
        let stream = StdStream::connect(path).unwrap();
        stream.set_read_timeout(Some(BOUND)).unwrap();
        let read = BufReader::new(stream.try_clone().unwrap());
        Self {
            stream,
            read,
            next: 0,
        }
    }

    /// The next line, or `None` at EOF or when none arrives within the bound.
    fn line(&mut self) -> Option<Value> {
        let mut line = String::new();
        match self.read.read_line(&mut line) {
            Ok(n) if n > 0 => Some(serde_json::from_str(&line).unwrap()),
            _ => None,
        }
    }

    /// The reply to one request, or `None` when it does not arrive within the bound.
    fn call(&mut self, method: &str, params: Value) -> Option<Value> {
        self.next += 1;
        let request = json!({"jsonrpc":"2.0","id":self.next,"method":method,"params":params});
        self.stream
            .write_all(format!("{request}\n").as_bytes())
            .unwrap();
        loop {
            let line = self.line()?;
            if line["id"] == self.next {
                return Some(line);
            }
        }
    }

    /// Half-close, then read to EOF: whether the server ended the connection
    /// within the bound.
    fn closed_by_server(mut self) -> bool {
        self.stream.shutdown(std::net::Shutdown::Write).unwrap();
        let mut line = String::new();
        loop {
            line.clear();
            match self.read.read_line(&mut line) {
                Ok(0) => return true,
                Ok(_) => {}
                Err(_) => return false,
            }
        }
    }
}

fn hello() -> Value {
    json!({"protocol":"cerastream-ipc/1","client":"close-test"})
}

fn authority() -> Value {
    json!({"topics":["status","error"],"snapshot":true,"authority":true})
}

/// GPT wiring r2 F3: an authority observer, which never dispatched prepare-start,
/// start or start-verified, closes on a one-worker server while another thread
/// holds `inner`. Its close takes no engine lock: the server ends the connection
/// (peer EOF), and a fresh connection's hello and authority subscribe are still
/// answered while `inner` is held.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn slice1_a_connection_with_no_start_closes_without_the_engine_lock() {
    let (engine, _, server) = setup();
    let path = server.path.clone();
    tokio::task::block_in_place(|| {
        let mut observer = Blocking::connect(&path);
        assert!(observer.call("hello", hello()).is_some(), "observer hello");
        let subscribed = observer
            .call("subscribe-events", authority())
            .expect("observer subscribe");
        assert_eq!(
            subscribed["result"]["subscribed"],
            json!(["status", "error"]),
            "{subscribed}"
        );
        let (held_tx, held) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let holder = {
            let engine = Arc::clone(&engine);
            std::thread::spawn(move || {
                let _inner = engine.inner.lock();
                held_tx.send(()).unwrap();
                let _ = released.recv();
            })
        };
        held.recv_timeout(BOUND).unwrap();
        let closed = observer.closed_by_server();
        let mut fresh = Blocking::connect(&path);
        let greeted = fresh.call("hello", hello());
        let subscribe = greeted
            .as_ref()
            .and_then(|_| fresh.call("subscribe-events", authority()));
        let snapshot = subscribe.as_ref().and_then(|_| fresh.line());
        release.send(()).unwrap();
        holder.join().unwrap();
        assert!(
            closed,
            "an observer's close parked the server's only worker on the engine lock"
        );
        let greeted = greeted.expect("a fresh hello was not answered while inner was held");
        assert_eq!(
            greeted["result"]["protocol"], "cerastream-ipc/1",
            "{greeted}"
        );
        let subscribe =
            subscribe.expect("an authority subscribe was not answered while inner was held");
        assert_eq!(
            subscribe["result"]["subscribed"],
            json!(["status", "error"]),
            "{subscribe}"
        );
        let snapshot = snapshot.expect("the authority snapshot did not follow its subscribe");
        assert_eq!(snapshot["params"]["snapshot"], true, "{snapshot}");
    });
}
