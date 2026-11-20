use std::io::Write;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use rustix::process::Signal;
use serde_json::json;

use super::{device_ids, read_log, Fixture, IpcClient, OwnedChild, TestDir};

const PROBE_ID: &str = "cs-settlement-probe";
const REGISTRY_EVENT_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) fn registry_round_trip(
    client: &mut IpcClient,
    dir: &TestDir,
    runtime: &Path,
    expected_ids: &[&str],
) {
    let subscribed = client.call("subscribe-events", Some(json!({"topics":["device"]})));
    assert_eq!(
        subscribed["result"]["subscribed"],
        json!(["device"]),
        "could not subscribe to registry events: {subscribed}",
    );

    // The probe is absent during both boots. Its owning client keeps it alive
    // until we kill that client, so add/remove can't coalesce in the debounce.
    let (mut commands, input) = UnixStream::pair().expect("PipeWire probe input stream");
    commands
        .set_write_timeout(Some(REGISTRY_EVENT_TIMEOUT))
        .expect("set PipeWire probe command deadline");
    let probe = OwnedChild::spawn(
        "PipeWire settlement probe",
        Command::new("pw-cli")
            .args(["--remote", Fixture::Restart.remote()])
            .env("XDG_RUNTIME_DIR", runtime)
            .env("PIPEWIRE_RUNTIME_DIR", runtime)
            .stdin(Stdio::from(OwnedFd::from(input)))
            .stdout(Stdio::null()),
    );
    writeln!(
        commands,
        "create-node adapter {{ factory.name=support.null-audio-sink node.name={PROBE_ID} \
         media.class=Audio/Source/Virtual audio.position=[ FL FR ] \
         adapter.auto-port-config={{ mode=dsp monitor=true position=preserve }} }}"
    )
    .expect("create transient source in the private graph");

    // The monitor publishes these events after flush_collect updates the
    // committed map used by list-devices, not when PipeWire sends a raw event.
    await_commit(client, dir, "added");
    let mut with_probe = expected_ids.to_vec();
    with_probe.push(PROBE_ID);
    with_probe.sort_unstable();
    assert_eq!(
        device_ids(client.call("list-devices", None)),
        with_probe,
        "registry did not converge to the private graph with the probe"
    );
    probe.stop(Signal::KILL);
    // Same subscription, installed before either transition.
    await_commit(client, dir, "removed");
}

fn await_commit(client: &IpcClient, dir: &TestDir, change: &str) {
    assert!(
        client.wait_event(REGISTRY_EVENT_TIMEOUT, |event| {
            event["type"] == "device"
                && event["change"] == change
                && event["device"]["input_id"] == PROBE_ID
        }),
        "no committed registry event {change} for {PROBE_ID}; events={:?}\n{}",
        client.events(),
        read_log(dir)
    );
    println!("RESTART_COMPLETENESS_REGISTRY_COMMIT change={change} id={PROBE_ID}");
}
