//! Force the source task to run before its state-change caller continues.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use gst::prelude::*;
use gstreamer as gst;

use super::{camera, CaptureState, Matrix, STANDBY_LEG_ID};

#[test]
fn returned_capture_produces_when_source_task_runs_before_control_thread() {
    let mut matrix = Matrix::streaming(vec![camera("hdmi", "video/x-raw")], "hdmi");
    matrix.checkpoint(CaptureState::Normal, "hdmi", &[]);
    matrix.registry(vec![]);
    matrix.checkpoint(CaptureState::Standby, STANDBY_LEG_ID, &["hdmi"]);

    let (delivered_tx, delivered_rx) = mpsc::sync_channel(1);
    let scheduling_acknowledged = Arc::new(AtomicBool::new(false));
    let acknowledged = Arc::clone(&scheduling_acknowledged);
    matrix
        .engine
        .set_test_leg_realizer(Arc::new(move |pipeline, switch, id, index| {
            let leg = crate::engine::capture_resilience_tests::realize_fake_playable(
                pipeline, switch, id, index,
            )?;
            let (activity_tx, activity_rx) = mpsc::sync_channel(1);
            leg.elements[0].static_pad("src").unwrap().add_probe(
                gst::PadProbeType::BUFFER,
                move |pad, _| {
                    let activity_tx = activity_tx.clone();
                    pad.add_probe(gst::PadProbeType::IDLE, move |_, _| {
                        if activity_tx.send(()).is_err() {
                            eprintln!("source activity receiver already released");
                        }
                        gst::PadProbeReturn::Remove
                    });
                    gst::PadProbeReturn::Remove
                },
            );
            let delivered_tx = delivered_tx.clone();
            leg.elements
                .last()
                .unwrap()
                .static_pad("src")
                .unwrap()
                .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                    if delivered_tx.send(()).is_err() {
                        eprintln!("capture delivery receiver already released");
                    }
                    gst::PadProbeReturn::Remove
                });
            let source_name = leg.elements[0].name();
            let activity_rx = Mutex::new(activity_rx);
            let acknowledged = Arc::clone(&acknowledged);
            pipeline.bus().unwrap().set_sync_handler(move |_, message| {
                if let gst::MessageView::StateChanged(change) = message.view() {
                    if change.current() == gst::State::Playing
                        && message
                            .src()
                            .is_some_and(|source| source.name() == source_name)
                    {
                        // Wait for the first push to finish before the caller
                        // can start another element, exposing an inactive pad.
                        let activity = activity_rx
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(2));
                        acknowledged.store(activity.is_ok(), Ordering::Release);
                        eprintln!("returned source's first activity: {activity:?}");
                    }
                }
                gst::BusSyncReply::Pass
            });
            Ok(Some(leg))
        }));

    matrix.registry(vec![camera("hdmi", "video/x-raw")]);
    let bus = matrix
        .engine
        .inner
        .lock()
        .session
        .as_ref()
        .unwrap()
        .pipeline
        .bus()
        .unwrap();
    bus.unset_sync_handler();
    assert!(
        scheduling_acknowledged.load(Ordering::Acquire),
        "returned source scheduling acknowledgement was not observed within 2 s; \
         forced first-push scheduling was not established"
    );
    let delivered = delivered_rx.recv_timeout(Duration::from_millis(750));
    assert!(
        delivered.is_ok(),
        "returned capture task stopped before delivering its first buffer: {delivered:?}"
    );
    matrix.checkpoint(CaptureState::Normal, "hdmi", &[]);
    let errors: Vec<_> = bus.iter_filtered(&[gst::MessageType::Error]).collect();
    assert!(
        errors.is_empty(),
        "capture rebind posted errors: {errors:?}"
    );
    matrix.sequence(&[
        CaptureState::Normal,
        CaptureState::Standby,
        CaptureState::Normal,
    ]);
}
