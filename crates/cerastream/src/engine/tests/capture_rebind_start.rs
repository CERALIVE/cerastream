//! Force the source task to run before its state-change caller continues.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use gst::prelude::*;
use gstreamer as gst;

use super::{camera, CaptureState, Matrix, STANDBY_LEG_ID};

#[test]
fn failed_live_reopen_keeps_standby_and_retries_the_camera() {
    use crate::engine::capture::{probe_capture_leg_spec, realize_capture_leg};
    use crate::engine::capture_rebind::bus_error::{
        attribute_bus_error, name_capture_leg_elements, CaptureErrorRouter,
    };
    use crate::engine::capture_resilience::LegReadiness;
    use cerastream_core::graph::{ElementSpec, GraphSpec};

    let usb = camera("usb", "video/x-raw");
    let mut matrix = Matrix::streaming(vec![usb.clone()], "usb");
    matrix.registry(vec![]);
    matrix.checkpoint(CaptureState::Standby, STANDBY_LEG_ID, &["usb"]);

    // The device opens for the probe, then disappears before the live source starts.
    let healthy = matrix.engine.test_leg_realizer.lock().clone().unwrap();
    let (attached, candidate) = mpsc::channel();
    matrix
        .engine
        .set_test_leg_realizer(Arc::new(move |pipeline, switch, id, index| {
            let file = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(file.path(), b"frame").unwrap();
            let mut spec = GraphSpec::new();
            let source = spec
                .push(ElementSpec::new("filesrc").prop("location", file.path().to_str().unwrap()));
            let tail = spec.push(ElementSpec::new("identity"));
            spec.link(source, tail);
            name_capture_leg_elements(&mut spec, id);
            assert_eq!(
                probe_capture_leg_spec(&spec, Duration::from_secs(2), None)?,
                LegReadiness::Playable
            );
            file.close().unwrap();
            let leg = realize_capture_leg(pipeline, switch, &spec, index)?;
            attached
                .send((leg.sink_pad.clone(), leg.elements.clone()))
                .unwrap();
            Ok(Some(leg))
        }));

    // Consume the source error while the route is still degraded. No later
    // bus message can correct a false success at commit.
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
    let router = CaptureErrorRouter::live(Arc::clone(&matrix.engine.inner));
    let (routed, errors) = mpsc::channel();
    bus.set_sync_handler(move |_, message| {
        if matches!(message.view(), gst::MessageView::Error(_))
            && attribute_bus_error(message.src()).as_deref() == Some("usb")
        {
            let _ = routed.send(router.route(message.src(), "camera reopen failed"));
            return gst::BusSyncReply::Drop;
        }
        gst::BusSyncReply::Pass
    });
    matrix.registry(vec![usb]);
    bus.unset_sync_handler();
    assert!(errors.try_recv().expect("live open failed").is_none());
    let (pad, elements) = candidate.try_recv().unwrap();
    assert!(pad.parent().is_none() && !pad.is_linked());
    for element in elements {
        assert!(element.parent().is_none());
        assert_eq!(element.current_state(), gst::State::Null);
    }
    matrix.checkpoint(CaptureState::Standby, STANDBY_LEG_ID, &["usb"]);
    {
        let inner = matrix.engine.inner.lock();
        let ctx = inner.session.as_ref().unwrap().rebind.as_ref().unwrap();
        assert_eq!(ctx.lanes["usb"].fast_attempts, 1);
        assert!(!ctx.committed_at.contains_key("usb"));
    }

    matrix.engine.set_test_leg_realizer(healthy);
    matrix.engine.capture_rebind_tick();
    matrix.checkpoint(CaptureState::Normal, "usb", &[]);
}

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
