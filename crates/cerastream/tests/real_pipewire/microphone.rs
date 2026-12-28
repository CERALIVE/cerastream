use std::io::Write;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};

use gstreamer as gst;
use gstreamer::prelude::*;
use rustix::process::Signal;

use super::child::OwnedChild;
use super::session::{self, Fixture};
use super::{engine_capture, Pipeline};

pub(super) const MICROPHONE: &str = "alsa_input.usb-microphone";

/// The session's own source is the other microphone, and the default input.
#[test]
fn a_missing_microphone_is_never_replaced_by_another_input() {
    session::run(
        "microphone::a_missing_microphone_is_never_replaced_by_another_input",
        Fixture::Clock {
            source_group: false,
        },
        |session| {
            assert_eq!(open().1, Outcome::Failed, "it is not plugged in yet");

            let (microphone, _commands) = plug_in();
            session.graph.wait_node(MICROPHONE);
            // The policy may list the microphone later than PipeWire does, so retry as the
            // engine does. The session's own deadline bounds this.
            let (_capture, outcomes) = loop {
                if let (capture, Outcome::Sound, outcomes) = open() {
                    break (capture, outcomes);
                }
            };
            session.graph.wait_heard(MICROPHONE);

            microphone.stop(Signal::KILL);
            assert_eq!(next(&outcomes), Outcome::Failed, "it was pulled");
        },
    );
}

#[derive(Debug, PartialEq)]
enum Outcome {
    Sound,
    Failed,
}

fn open() -> ((Pipeline, Pipeline), Outcome, Receiver<Outcome>) {
    let (capture, program, _) = engine_capture(MICROPHONE);
    let (sound, outcomes) = mpsc::channel();
    let failed = sound.clone();
    let sink = capture.0.iterate_sinks().next().unwrap().unwrap();
    sink.static_pad("sink")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            let _ = sound.send(Outcome::Sound);
            gst::PadProbeReturn::Remove
        });
    capture
        .0
        .bus()
        .unwrap()
        .set_sync_handler(move |_, message| {
            if let gst::MessageView::Error(error) = message.view() {
                println!("CAPTURE {}", error.error());
                let _ = failed.send(Outcome::Failed);
            }
            gst::BusSyncReply::Pass
        });
    program.play();
    // A refused open also posts an error, which is what the test waits for.
    let _ = capture.0.set_state(gst::State::Playing);
    let outcome = next(&outcomes);
    ((capture, program), outcome, outcomes)
}

fn next(outcomes: &Receiver<Outcome>) -> Outcome {
    outcomes
        .recv_timeout(session::BUDGET)
        .expect("the capture delivers sound or fails")
}

/// The microphone lives as long as the client that owns it.
pub(super) fn plug_in() -> (OwnedChild, UnixStream) {
    let (mut commands, input) = UnixStream::pair().expect("microphone command stream");
    let microphone = OwnedChild::spawn(
        "microphone",
        Command::new("pw-cli")
            .stdin(Stdio::from(OwnedFd::from(input)))
            .stdout(Stdio::null()),
    );
    writeln!(
        commands,
        "create-node adapter {{ factory.name=support.null-audio-sink node.name={MICROPHONE} \
         media.class=Audio/Source/Virtual audio.position=[ FL FR ] \
         adapter.auto-port-config={{ mode=dsp monitor=true position=preserve }} }}"
    )
    .expect("plug the microphone in");
    (microphone, commands)
}
