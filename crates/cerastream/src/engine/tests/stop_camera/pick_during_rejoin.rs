//! The operator picks another second camera while the engine reopens the lost one. The inset
//! is one input of the compositor, so only one of them can have it. The pick wins: the
//! rejoin closes its camera and leaves.

use super::*;
use crate::engine::EngineError;

/// A camera change on its way, held where it asks a running rejoin to leave.
struct Pick {
    peer: Peer,
    asked: oneshot::Receiver<()>,
    go: mpsc::Sender<()>,
}

/// Choose `camera` as the second input, with a real `change-config`.
async fn pick(cameras: &Cameras, camera: &DiscoveredDevice) -> Pick {
    *cameras.engine.layout_test_spec.lock() = Some(named(&camera.id, source()));
    let (asked, go) = cameras.hold("swap-wait", false);
    let mut peer = Peer::connect(&cameras.server).await;
    peer.send(
        "change-config",
        json!({"stream_id":cameras.stream,"attempt_id":"pick",
            "composition":{"secondary_input_id":camera.id,"layout":"pip-top-right"}}),
    )
    .await;
    Pick { peer, asked, go }
}

impl Pick {
    /// The reply, with `rejoin` let go once the change asked it to leave. A change that never
    /// asks is answered while the rejoin is still held.
    async fn answered(mut self, rejoin: mpsc::Sender<()>) -> Value {
        let early = tokio::select! {
            reply = self.peer.next() => Some(reply),
            _ = &mut self.asked => None,
        };
        rejoin.send(()).unwrap();
        match early {
            Some(reply) => reply,
            None => {
                self.go.send(()).unwrap();
                self.peer.next().await
            }
        }
    }
}

fn another() -> DiscoveredDevice {
    DiscoveredDevice::video("another", "/dev/video990")
}

/// `picked` has the inset for itself, the stream goes on, and nothing waits for `lost`. The
/// compositor has one input for each camera in the picture, and no more.
fn assert_picked(cameras: &Cameras, reply: &Value, picked: &str, lost: &str, case: &str) {
    assert_eq!(reply["result"]["phase"], "applied", "{case}: {reply}");
    assert_eq!(reply["result"]["state"], "streaming", "{case}: {reply}");
    assert!(cameras.has_leg(picked), "{case}");
    assert!(!cameras.has_leg(lost) && !cameras.degraded(lost), "{case}");
    let inner = cameras.engine.inner.lock();
    let session = inner.session.as_ref().unwrap();
    let inputs = cameras.compositor.sink_pads().len();
    assert_eq!(inputs, session.legs.len(), "{case}");
    let layout = session.composition.as_ref().unwrap();
    assert_eq!(layout.secondary_input_id, picked, "{case}");
}

/// The rejoin already has the inset. The operator picks another camera, or the lost one
/// itself, which discovery lists under a new number while the engine has it open.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pick_gets_the_inset_from_a_rejoin_that_has_it() {
    for renumbered in [false, true] {
        let cameras = Cameras::new(false, source());
        let lost = cameras.secondary.id.clone();
        let mut returned = cameras.secondary.clone();
        let mut picked = another();
        if renumbered {
            returned = DiscoveredDevice::video("secondary", "/dev/video991");
            returned.serial = Some("serial-S".into());
            let mut inner = cameras.engine.inner.lock();
            let session = inner.session.as_mut().unwrap();
            session
                .cameras
                .set_identity(&lost, stable_identity(&returned));
            drop(inner);
            for (at, spec) in REJOIN_SPEC.lock().iter_mut() {
                if at == &cameras.pipeline {
                    *spec = named(&returned.id, source());
                }
            }
            picked = returned.clone();
        }
        discover(&cameras.engine, &[&cameras.primary, &returned, &picked]);
        let (attached, rejoin) = cameras.hold("rejoin-activate", false);
        let tick = cameras.tick();
        reached(attached, "the rejoin's camera in the graph").await;
        assert_eq!(cameras.compositor.sink_pads().len(), 2);

        let reply = pick(&cameras, &picked).await.answered(rejoin).await;
        joined(tick);
        let case = format!("the lost camera itself: {renumbered}");
        assert_picked(&cameras, &reply, &picked.id, &lost, &case);
    }
}

/// The rejoin leaves as soon as it is asked: while its check waits for a picture, before it
/// starts the camera in the graph, and while it waits for the picture there. So the camera
/// opens for the check alone. The rejoin did not fail, and no notice says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rejoin_that_leaves_for_a_pick_is_no_failed_one() {
    for (step, admitted, silent, graph) in [
        ("rejoin-probe", true, true, gst::State::Null),
        ("rejoin-activate", false, false, gst::State::Paused),
        // No picture flows in a graph at READY, and the rejoin waits for one.
        ("rejoin-picture", false, false, gst::State::Ready),
    ] {
        let frames = Frames::new(step);
        let camera = if silent {
            secondary_picture::silent(&frames)
        } else {
            frames.spec()
        };
        let cameras = Cameras::new(false, camera);
        cameras.pipeline.set_state(graph).unwrap();
        let picked = another();
        discover(
            &cameras.engine,
            &[&cameras.primary, &cameras.secondary, &picked],
        );
        let mut events = cameras.engine.bus.get().unwrap().subscribe();
        let (waiting, rejoin) = cameras.hold(step, admitted);
        let tick = cameras.tick();
        reached(waiting, step).await;
        // Read now: the kernel reports opens that nobody read in between as one.
        let checked = frames.opens();

        // READY and PAUSED are intentional for the losing rejoin. Once it
        // yields the slot, run the winning pick against a playing compositor.
        let (claimed, activate) = cameras.hold("swap-prepare", false);
        let change = pick(&cameras, &picked).await;
        let play = async {
            reached(claimed, "the pick acquired the input slot").await;
            cameras.pipeline.set_state(gst::State::Null).unwrap();
            let main = cameras.source_of(&cameras.primary.id);
            play_live(&cameras, &main.static_pad("src").unwrap()).await;
            activate.send(()).unwrap();
        };
        let (reply, ()) = tokio::join!(change.answered(rejoin), play);
        joined(tick);
        assert_picked(&cameras, &reply, &picked.id, &cameras.secondary.id, step);
        let opens = (checked, frames.opens());
        let expected = if silent { (0, 1) } else { (1, 0) };
        assert_eq!(opens, expected, "{step}");
        while let Ok(event) = events.try_recv() {
            let failed = matches!(&event.params, Event::Error { reason: Some(reason), .. }
                if reason.contains("refused"));
            assert!(!failed, "{step}: {:?}", event.params);
        }
        cameras.pipeline.set_state(gst::State::Null).unwrap();
    }
}

/// Both cameras are lost and back. The rejoin of the first is under way, the one of the
/// second waits its turn, and the pick makes it pointless.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rejoin_planned_before_a_pick_is_not_begun_after_it() {
    let cameras = Cameras::new(false, source());
    let (first, second) = (cameras.primary.id.clone(), cameras.secondary.id.clone());
    let picked = another();
    discover(
        &cameras.engine,
        &[&cameras.primary, &cameras.secondary, &picked],
    );
    CaptureErrorRouter::live(Arc::clone(&cameras.engine.inner))
        .route(Some(cameras.source_of(&first).upcast_ref()), "read failed");
    {
        let mut inner = cameras.engine.inner.lock();
        let session = inner.session.as_mut().unwrap();
        session.cameras.set_lost(&[first.clone(), second.clone()]);
        let builds = &mut session.rebind.as_mut().unwrap().builds;
        let build = builds[&second].with_selected(first.clone());
        builds.insert(first.clone(), build);
    }
    let (entered, waiting) = oneshot::channel();
    let (rejoin, resume) = mpsc::channel();
    let held = parking_lot::Mutex::new(Some((entered, resume)));
    let opened = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let opens = Arc::clone(&opened);
    cameras
        .engine
        .set_test_leg_realizer(Arc::new(move |pipeline, compositor, id, index| {
            opens.lock().push(id.to_string());
            let first = held.lock().take();
            if let Some((entered, resume)) = first {
                entered.send(()).unwrap();
                resume
                    .recv_timeout(BOUND)
                    .map_err(|e| EngineError::Internal(e.to_string()))?;
                return Ok(None);
            }
            let inset = CaptureLegTarget::Compositor {
                element: compositor.clone(),
                pad_index: 1,
                alpha: None,
                rectangle: None,
            };
            realize_capture_leg_into(pipeline, &inset, &named(id, source()), index).map(Some)
        }));
    let tick = cameras.tick();
    reached(waiting, "the rejoin of the first camera").await;

    let reply = pick(&cameras, &picked).await.answered(rejoin).await;
    joined(tick);
    assert_eq!(*opened.lock(), [first], "the lost second camera was opened");
    assert_picked(
        &cameras,
        &reply,
        &picked.id,
        &second,
        "planned before the pick",
    );
}

/// A camera driver can keep the rejoin in a call. The pick is refused in time then, and the
/// stream and the rejoin go on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pick_is_refused_while_a_rejoin_cannot_leave() {
    let cameras = Cameras::new(false, source());
    let picked = another();
    discover(
        &cameras.engine,
        &[&cameras.primary, &cameras.secondary, &picked],
    );
    let (attached, rejoin) = cameras.hold("rejoin-activate", false);
    let tick = cameras.tick();
    reached(attached, "the rejoin's camera in the graph").await;

    let mut pick = pick(&cameras, &picked).await;
    pick.go.send(()).unwrap();
    let reply = pick.peer.next().await;
    assert_eq!(reply["result"]["phase"], "reverted", "{reply}");
    let reason = reply["result"]["reason"].as_str().unwrap();
    assert!(reason.contains("capture-source-unavailable"), "{reason}");
    assert!(reason.contains(&picked.id), "{reason}");
    assert_eq!(reply["result"]["state"], "streaming", "{reply}");
    rejoin.send(()).unwrap();
    joined(tick);
    assert!(cameras.has_leg(&cameras.secondary.id) && !cameras.has_leg(&picked.id));
    assert_eq!(cameras.compositor.sink_pads().len(), 2);
}

/// A camera can close so slowly that the pick gives up while the rejoin leaves for it, during
/// its check or in the graph. The rejoin still left for a pick, so it is no failed one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rejoin_that_leaves_too_late_for_a_pick_is_no_failed_one() {
    for (step, admitted, silent, graph) in [
        ("rejoin-probe", true, true, gst::State::Null),
        // No picture flows in a graph at READY, and the rejoin waits for one.
        ("rejoin-picture", false, false, gst::State::Ready),
    ] {
        let mut camera = GraphSpec::new();
        camera.push(held_element());
        let picture = camera.push(ElementSpec::new("videotestsrc"));
        if silent {
            let valve = camera.push(ElementSpec::new("valve").prop("drop", "true"));
            camera.link(picture, valve);
        }
        let layout = json!({"layout":"pip-top-right"});
        let kind = HardwareKind::Rk3588;
        let cameras = Cameras::closing_within(Some(BOUND), kind, false, camera, layout);
        cameras.pipeline.set_state(graph).unwrap();
        let picked = another();
        discover(
            &cameras.engine,
            &[&cameras.primary, &cameras.secondary, &picked],
        );
        let mut events = cameras.engine.bus.get().unwrap().subscribe();
        let (waiting, rejoin) = cameras.hold(step, admitted);
        let tick = cameras.tick();
        reached(waiting, step).await;
        let (closing, closed) = hold_step(
            capture_leg_element_name(&cameras.secondary.id, 0),
            gst::StateChange::ReadyToNull,
        );

        let mut pick = pick(&cameras, &picked).await;
        reached(pick.asked, "the pick's wait").await;
        rejoin.send(()).unwrap();
        reached(closing, "the close of a rejoin that leaves").await;
        pick.go.send(()).unwrap();
        let reply = pick.peer.next().await;
        assert_eq!(reply["result"]["phase"], "reverted", "{step}: {reply}");
        closed.send(()).unwrap();
        joined(tick);

        let failed = {
            let inner = cameras.engine.inner.lock();
            let lanes = &inner
                .session
                .as_ref()
                .unwrap()
                .rebind
                .as_ref()
                .unwrap()
                .lanes;
            let lane = lanes.get(&cameras.secondary.id);
            lane.map_or(0, |lane| lane.fast_attempts)
        };
        assert_eq!(failed, 0, "{step}: counted as a failed attempt");
        while let Ok(event) = events.try_recv() {
            let refused = matches!(&event.params, Event::Error { reason: Some(reason), .. }
                if reason.contains("refused"));
            assert!(!refused, "{step}: {:?}", event.params);
        }
        assert!(cameras.degraded(&cameras.secondary.id), "{step}");
        cameras.pipeline.set_state(gst::State::Null).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_operator_stop_ends_a_picks_wait_for_a_rejoin() {
    let cameras = Cameras::new(false, source());
    let picked = another();
    discover(
        &cameras.engine,
        &[&cameras.primary, &cameras.secondary, &picked],
    );
    let (mut observer, _) = observe(&cameras.server).await;
    let (attached, rejoin) = cameras.hold("rejoin-activate", false);
    let tick = cameras.tick();
    reached(attached, "the rejoin's camera in the graph").await;

    let mut pick = pick(&cameras, &picked).await;
    reached(pick.asked, "the pick's wait").await;
    pick.go.send(()).unwrap();
    timeout(Duration::from_secs(1), async {
        let mut stop = cameras.matched_stop(&mut observer).await;
        assert_eq!(pick.peer.next().await["result"]["reason"], "stopped");
        rejoin.send(()).unwrap();
        assert_eq!(stop.next().await["result"]["outcome"], "released");
    })
    .await
    .expect("the Stop waited for the pick's two seconds");
    joined(tick);
}
