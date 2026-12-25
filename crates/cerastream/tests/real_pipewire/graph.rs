use std::collections::BTreeMap;
use std::process::{ChildStdout, Command};
use std::sync::mpsc::{self, Receiver};
use std::time::Instant;

use serde_json::Value;

use super::session::{reader_task, BUDGET};

pub struct Graph {
    events: Receiver<Result<Value, serde_json::Error>>,
    objects: BTreeMap<u64, Value>,
}

#[derive(Debug)]
pub struct Drivers {
    pub source: String,
    pub stream: String,
}

impl Drivers {
    pub fn both_dummy(&self) -> bool {
        self.source == "Dummy-Driver" && self.stream == "Dummy-Driver"
    }
}

impl Graph {
    pub fn observe(stdout: ChildStdout) -> (Self, Receiver<()>) {
        let (send, events) = mpsc::channel();
        let reader = reader_task(move || {
            for event in serde_json::Deserializer::from_reader(stdout).into_iter::<Value>() {
                if send.send(event).is_err() {
                    break;
                }
            }
        });
        (
            Self {
                events,
                objects: BTreeMap::new(),
            },
            reader,
        )
    }

    fn wait(&mut self, label: &str, ready: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + BUDGET;
        while !ready(self) {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .unwrap_or_else(|| {
                    panic!(
                        "{label} event deadline {BUDGET:?} expired; nodes={:?}",
                        self.nodes()
                    )
                });
            let event = self
                .events
                .recv_timeout(remaining)
                .unwrap_or_else(|e| panic!("{label} event deadline: {e}; nodes={:?}", self.nodes()))
                .expect("valid pw-dump JSON while waiting for a graph event");
            for object in event.as_array().expect("pw-dump array") {
                let id = object["id"].as_u64().expect("object id");
                if object.get("info") == Some(&Value::Null) {
                    self.objects.remove(&id);
                } else {
                    merge(self.objects.entry(id).or_insert(Value::Null), object);
                }
            }
        }
    }

    pub fn wait_ready(&mut self, source: &str) {
        self.wait("source appeared and policy registered", |graph| {
            graph.node(source).is_some()
                && graph.objects.values().any(|object| {
                    object["info"]["props"]["application.name"]
                        .as_str()
                        .is_some_and(|name| name.starts_with("WirePlumber"))
                })
        });
    }

    pub fn wait_running(&mut self) {
        self.wait("source and capture stream running", |graph| {
            ["cerastream-test-source", "cerastream-test-stream"]
                .iter()
                .all(|name| {
                    graph
                        .node(name)
                        .is_some_and(|node| node["info"]["state"] == "running")
                })
        });
    }

    pub fn wait_node(&mut self, name: &str) {
        self.wait(name, |graph| graph.node(name).is_some());
    }

    /// Wait until the capture stream hears `source` and nothing else.
    pub fn wait_heard(&mut self, source: &str) {
        self.wait("the stream hears one source", |graph| {
            let id = |name| graph.node(name).map(|node| &node["id"]);
            let mut heard = graph.objects.values().filter_map(|object| {
                let link = &object["info"];
                (object["type"] == "PipeWire:Interface:Link"
                    && Some(&link["input-node-id"]) == id("cerastream-test-stream"))
                .then_some(&link["output-node-id"])
            });
            let first = heard.next();
            first.is_some() && first == id(source) && heard.all(|other| Some(other) == first)
        });
    }

    fn nodes(&self) -> Vec<(&Value, &Value, &Value, &Value)> {
        self.objects
            .values()
            .map(|object| {
                (
                    &object["id"],
                    &object["info"]["props"]["node.name"],
                    &object["info"]["props"]["application.name"],
                    &object["info"]["state"],
                )
            })
            .collect()
    }

    fn node(&self, name: &str) -> Option<&Value> {
        self.objects.values().find(|object| {
            object["type"] == "PipeWire:Interface:Node"
                && object["info"]["props"]["node.name"] == name
        })
    }

    pub fn drivers(&self) -> Drivers {
        let output = Command::new("timeout")
            .args(["8", "pw-top", "-b", "-n", "2"])
            .output()
            .expect("bounded pw-top");
        assert!(output.status.success(), "pw-top exit {}", output.status);
        let text = String::from_utf8(output.stdout).expect("pw-top UTF-8");
        println!("pw-top -b -n 2 exit=0\n{text}");
        let source_id = self.node("cerastream-test-source").unwrap()["id"]
            .as_u64()
            .unwrap();
        let stream_id = self.node("cerastream-test-stream").unwrap()["id"]
            .as_u64()
            .unwrap();
        let (source, stream) = driver_ids(&text, source_id, stream_id);
        let name = |id: u64| {
            self.objects[&id]["info"]["props"]["node.name"]
                .as_str()
                .expect("driver name")
                .to_string()
        };
        Drivers {
            source: name(source),
            stream: name(stream),
        }
    }
}

pub(super) fn driver_ids(text: &str, source_id: u64, stream_id: u64) -> (u64, u64) {
    let mut driver = None;
    let mut source = None;
    let mut stream = None;
    for line in text.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        let Some(id) = fields.get(1).and_then(|id| id.parse::<u64>().ok()) else {
            continue;
        };
        // pw-top uses '=' for async followers and '+' for other followers.
        if !fields.contains(&"+") && !fields.contains(&"=") {
            driver = Some(id);
        }
        if id == source_id {
            source = driver;
        }
        if id == stream_id {
            stream = driver;
        }
    }
    (
        source.expect("source listed under a driver"),
        stream.expect("stream listed under a driver"),
    )
}

fn merge(target: &mut Value, update: &Value) {
    if let (Some(target), Some(update)) = (target.as_object_mut(), update.as_object()) {
        for (key, value) in update {
            merge(target.entry(key).or_insert(Value::Null), value);
        }
    } else {
        *target = update.clone();
    }
}
