use std::{collections::VecDeque, fmt, time::Instant};

use serde_json::{json, Value};

const EVENT_LIMIT: usize = 32;

pub(super) struct SubscriberHistory {
    started: Instant,
    now: fn() -> Instant,
    events: VecDeque<Value>,
}

impl SubscriberHistory {
    pub(super) fn new() -> Self {
        Self::with_clock(Instant::now)
    }

    fn with_clock(now: fn() -> Instant) -> Self {
        Self {
            started: now(),
            now,
            events: VecDeque::with_capacity(EVENT_LIMIT),
        }
    }

    pub(super) fn receive(&mut self, frame: &Value) {
        if frame["method"] != "event" {
            return;
        }
        let receipt_us = (self.now)().duration_since(self.started).as_micros();
        let event = &frame["params"];
        if self.events.len() == EVENT_LIMIT {
            self.events.pop_front();
        }
        // Keep lifecycle fields, never raw IPC payloads or free-form error text.
        let short = |value: &Value| {
            value
                .as_str()
                .map(|text| text.chars().take(96).collect::<String>())
        };
        self.events.push_back(json!({
            "receipt_us": receipt_us,
            "seq": event["seq"].as_u64(),
            "type": short(&event["type"]),
            "code": short(&event["code"]),
            "snapshot": event["snapshot"].as_bool(),
            "state": short(&event["state"]),
            "stream_id": short(&event["stream_id"]),
            "vacant": event["vacant"].as_bool(),
            "stop_cause": short(&event["stop_cause"]),
            "last_end_stream_id": short(&event["last_end"]["stream_id"]),
            "last_end_outcome": short(&event["last_end"]["outcome"]),
        }));
    }
}

impl fmt::Display for SubscriberHistory {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("[")?;
        for (index, event) in self.events.iter().enumerate() {
            if index != 0 {
                formatter.write_str(", ")?;
            }
            write!(formatter, "{event}")?;
        }
        formatter.write_str("]")
    }
}

#[tokio::test(start_paused = true)]
async fn subscriber_timeout_reports_the_last_32_received_events() {
    use super::{AsyncWriteExt, BufReader, Peer, UnixStream};
    use std::time::Duration;

    let (socket, mut sender) = UnixStream::pair().unwrap();
    let (read, write) = socket.into_split();
    let mut peer = Peer {
        read: BufReader::new(read),
        write,
        last: 0,
        history: Some(SubscriberHistory::with_clock(|| {
            tokio::time::Instant::now().into_std()
        })),
    };
    for seq in 1..=34_u64 {
        tokio::time::advance(Duration::from_millis(1)).await;
        let frame = json!({"method": "event", "params": {"type": "status", "seq": seq}});
        sender
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .unwrap();
        peer.read.get_ref().readable().await.unwrap();
        peer.next().await;
    }
    sender
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":null}\n")
        .await
        .unwrap();
    peer.read.get_ref().readable().await.unwrap();
    peer.next().await;

    // Leave the writer open and silent to exercise expiry, not EOF.
    let failure = tokio::spawn(async move { peer.next().await })
        .await
        .expect_err("a silent peer should time out")
        .into_panic();
    drop(sender);
    let text = failure.downcast_ref::<String>().unwrap();
    let (message, history) = text.split_once('\n').expect("timeout omitted the history");
    assert_eq!(message, "control response: Elapsed(())");
    let events = history
        .strip_prefix("recent subscriber events (oldest first): ")
        .expect("timeout history label changed");
    let events: Vec<Value> = serde_json::from_str(events).unwrap();
    let receipts: Vec<_> = events
        .iter()
        .map(|event| {
            (
                event["seq"].as_u64().unwrap(),
                event["receipt_us"].as_u64().unwrap(),
            )
        })
        .collect();
    let expected: Vec<_> = (3..=34).map(|seq| (seq, seq * 1_000)).collect();
    assert_eq!(receipts, expected);
}
