//! The same pairs with a compositor that draws the inset alone. A lost main camera costs no new graph then:
//! the inset fills the picture that is on air, and the camera comes back behind it.

use super::*;
use crate::engine::capture::hdmirx::node::SourceChanges;
use crate::engine::encode::VIDEO_COMPOSITOR_NAME;
use cerastream_ipc::error::{CaptureCause, EngineError};
use cerastream_ipc::events::SuspensionKind;

/// One picture at 30 fps and one packet of sound, in ticks of the 90 kHz clock.
const STEPS: [u64; 2] = [3000, 1800];

/// [`isolated`], with that compositor.
fn draws_alone() -> bool {
    let own = isolated();
    DRAWS_ALONE.store(own, Ordering::SeqCst);
    own
}

impl Pair {
    /// What CeraUI is told: the camera on air, whether the pair waits for its main camera, and the cameras
    /// that it can offer to switch to.
    fn tells(&self) -> (String, bool, Vec<String>) {
        let encode = {
            let inner = self.engine.inner.lock();
            inner.session.as_ref().unwrap().active_encode()
        };
        let waits = encode.capture.unwrap().suspension;
        let waits = waits.is_some_and(|own| own.kind == SuspensionKind::CompositionPrimaryAbsent);
        let offers = encode.switch_targets.unwrap().into_iter();
        let offers = offers.map(|own| own.input_id).collect();
        (encode.active_input.unwrap(), waits, offers)
    }

    /// The main camera is unplugged. The inset fills the picture before the engine has looked after anything.
    async fn is_covered(&mut self) {
        let cover = 1 - self.main;
        let (graph, name) = (self.graph(), CAMERAS[cover].0.to_owned());
        self.plays(cover).await;
        camera_pictures::expect(vec![(1, Look::one(cover))]);
        self.unplug(self.main, vec![row(cover), microphone()]);
        camera_pictures::arrives(Look::one(cover)).await.unwrap();
        self.is_down().await;
        assert_eq!(self.graph(), graph);
        assert_eq!(self.tells(), (name.clone(), true, vec![name]));
    }

    /// The compositor fails, and the layout knows it.
    async fn has_a_compositor_error(&self) {
        let compositor = self.graph().by_name(VIDEO_COMPOSITOR_NAME).unwrap();
        gst::element_error!(compositor, gst::StreamError::Failed, ("refused"));
        let faults = async {
            let down = || {
                let inner = self.engine.inner.lock();
                let layout = inner.session.as_ref().unwrap().composition.as_ref();
                layout.is_some_and(|own| own.is_down())
            };
            while !down() {
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), faults)
            .await
            .expect("the layout notices the fault");
    }

    /// The HDMI receiver of that camera reports a new signal.
    fn has_a_new_signal(&self, at: usize) {
        let changed = Arc::new(SourceChanges::Mock(AtomicBool::new(true)));
        let mut inner = self.engine.inner.lock();
        let session = inner.session.as_mut().unwrap();
        let sources = &mut session.rebind.as_mut().unwrap().source_changes;
        sources.insert(CAMERAS[at].0.into(), changed);
    }

    /// The engine looks after the stream as it does ten times a second, for as long as `going`.
    async fn runs_while(&self, going: impl Fn() -> bool) {
        let running = async {
            while going() {
                self.engine.settled_rebind_tick();
                self.engine.composition_suspend_tick();
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let limit = Duration::from_secs(20);
        tokio::time::timeout(limit, running)
            .await
            .expect("it takes too long");
    }

    async fn ends(self) {
        self.receiver.expect_program(&self.engine);
        self.engine.stop(None).await.unwrap();
    }
}

async fn goes_on_in_its_graph(main: usize) {
    let mut pair = Pair::start(main).await;
    let (stream, set, graph) = (pair.stream(), pair.settings(), pair.graph());
    let cover = 1 - main;
    pair.receiver.expect_program(&pair.engine);
    let mark = pair.receiver.mark();
    pair.is_covered().await;
    assert_eq!(pair.goes_on().await, 0, "it stays");
    camera_pictures::arrives(Look::one(cover)).await.unwrap();
    assert_eq!(pair.settings(), set);

    pair.comes_back(cover).await;
    // The main camera is checked and opened. The other one just goes on.
    assert_eq!([opened(cover), opened(main)], [0, 2]);
    let name = CAMERAS[main].0.to_owned();
    assert_eq!(pair.tells(), (name, false, vec![]));
    assert_eq!((pair.settings(), pair.graph()), (set, graph));
    assert_eq!(pair.stream(), stream);
    check_program(&pair.engine, "1920x1080", 30);
    pair.receiver.expect_program(&pair.engine);
    pair.receiver.expect_even_steps(mark, STEPS);
    pair.ends().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_mjpeg_inset_fills_the_picture_and_the_h264_main_camera_comes_back() {
    if draws_alone() {
        goes_on_in_its_graph(MAIN).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_h264_inset_fills_the_picture_and_the_mjpeg_main_camera_comes_back() {
    if draws_alone() {
        goes_on_in_its_graph(SECOND).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pair_goes_on_every_time_with_a_60_fps_inset() {
    if draws_alone() {
        drop_out_in_turn(MAIN, false, 30).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pair_goes_on_every_time_with_a_60_fps_main_camera() {
    if draws_alone() {
        drop_out_in_turn(SECOND, false, 60).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pair_goes_on_every_time_after_one_switch() {
    if draws_alone() {
        drop_out_in_turn(MAIN, true, 30).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_inset_that_fills_the_picture_can_lead_the_pair_and_back() {
    if draws_alone() {
        swaps(MAIN).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_newcomer_on_the_number_of_the_lost_main_camera_comes_in_behind_the_cover() {
    if draws_alone() {
        is_led_by_a_60_fps_newcomer().await;
    }
}

/// The main camera is back, but viewers see it only after three seconds of pictures without a pause.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_returned_main_camera_stays_hidden_until_it_has_sent_for_three_seconds() {
    if !draws_alone() {
        return;
    }
    let mut pair = Pair::start(MAIN).await;
    pair.is_covered().await;
    camera_pictures::expect(vec![(1, Look::one(SECOND)), (2, pair.both())]);
    plug_in_all();
    pair.lists(vec![row(MAIN), row(SECOND), microphone()]);
    pair.runs_while(|| !pair.has(MAIN)).await;
    pair.plays(MAIN).await;
    let since = Instant::now();
    pair.runs_while(|| since.elapsed() < Duration::from_secs(2))
        .await;
    SILENT.lock().push(CAMERAS[MAIN].0.into());
    let since = Instant::now();
    pair.runs_while(|| since.elapsed() < Duration::from_millis(1500))
        .await;
    assert!(pair.tells().1, "the pause counts");
    SILENT.lock().clear();
    let since = Instant::now();
    pair.runs_while(|| pair.tells().1).await;
    assert!(since.elapsed() >= Duration::from_secs(3));
    camera_pictures::arrives(pair.both()).await.unwrap();
    pair.ends().await;
}

/// The camera that comes back is not asked for the time it was away. Each of those copies would be scaled.
async fn sends_no_copies_for_the_time_before(main: usize) {
    let mut pair = Pair::start(main).await;
    pair.is_covered().await;
    let since = Instant::now();
    pair.runs_while(|| since.elapsed() < Duration::from_secs(3))
        .await;
    pair.comes_back(1 - main).await;
    let copies = {
        let inner = pair.engine.inner.lock();
        let mut legs = inner.session.as_ref().unwrap().legs.iter();
        let leg = legs.find(|leg| leg.id == CAMERAS[main].0).unwrap();
        let is_rate = |own: &&gst::Element| own.factory().is_some_and(|f| f.name() == "videorate");
        let rate = leg.elements.iter().find(is_rate).unwrap();
        rate.property::<u64>("duplicate")
    };
    assert!(copies < 30, "{copies} copies");
    pair.ends().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_returned_camera_sends_no_copies_for_the_time_before() {
    if draws_alone() {
        sends_no_copies_for_the_time_before(SECOND).await;
    }
}

/// The inset is unplugged too while it fills the picture. The main camera is already back behind it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_main_camera_that_is_back_takes_over_from_a_lost_cover() {
    if !draws_alone() {
        return;
    }
    let mut pair = Pair::start(MAIN).await;
    let graph = pair.graph();
    pair.is_covered().await;
    plug_in_all();
    pair.lists(vec![row(MAIN), row(SECOND), microphone()]);
    pair.runs_while(|| !pair.has(MAIN)).await;
    pair.plays(MAIN).await;
    camera_pictures::expect(vec![(1, Look::one(SECOND)), (2, Look::one(MAIN))]);
    pair.unplug(SECOND, vec![row(MAIN), microphone()]);
    camera_pictures::arrives(Look::one(MAIN)).await.unwrap();
    let front = CAMERAS[MAIN].0.to_owned();
    assert_eq!(pair.tells(), (front, false, vec![]));

    camera_pictures::expect(vec![(1, Look::one(MAIN)), (2, pair.both())]);
    plug_in_all();
    pair.lists(vec![row(MAIN), row(SECOND), microphone()]);
    assert_eq!(pair.goes_on().await, 0);
    camera_pictures::arrives(pair.both()).await.unwrap();
    assert_eq!(pair.graph(), graph);
    pair.ends().await;
}

/// Neither camera is left. There is nothing to wait for then: one black graph, and it stays.
async fn loses_both(first: usize) {
    let mut pair = Pair::start(MAIN).await;
    let stream = pair.stream();
    let last = 1 - first;
    pair.plays(SECOND).await;
    let left = Look::one(last);
    camera_pictures::expect(vec![(1, left), (2, Look::BLACK)]);
    pair.unplug(first, vec![row(last), microphone()]);
    camera_pictures::arrives(left).await.unwrap();
    pair.unplug(last, vec![microphone()]);
    let gone = async {
        while pair.has(last) {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), gone)
        .await
        .expect("the layout notices the loss");
    pair.engine.composition_suspend_tick();
    let asks = pair.engine.inner.lock().intent.pending.is_some();
    assert!(asks, "it does not wait for two seconds");
    assert_eq!(pair.goes_on().await, 1, "one black graph");
    camera_pictures::arrives(Look::BLACK).await.unwrap();
    assert_eq!(pair.goes_on().await, 0, "it stays");

    let one = [MAIN, SECOND].map(|at| (2, Look::one(at)));
    let mut now = vec![(1, Look::BLACK), (3, pair.both())];
    now.extend(one);
    camera_pictures::expect(now);
    plug_in_all();
    pair.lists(vec![row(MAIN), row(SECOND), microphone()]);
    assert_eq!(pair.goes_on().await, 1, "one graph for the pair");
    camera_pictures::arrives(pair.both()).await.unwrap();
    pair.is_covered().await;
    assert_eq!(pair.stream(), stream);
    pair.ends().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_cover_leaves_one_black_graph_at_once() {
    if draws_alone() {
        loses_both(MAIN).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_main_camera_lost_after_its_inset_leaves_one_black_graph_at_once() {
    if draws_alone() {
        loses_both(SECOND).await;
    }
}

/// One camera that is unplugged reports two errors, and the second one can come much later.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_error_of_one_unplugged_camera_is_one_loss() {
    if !draws_alone() {
        return;
    }
    let mut pair = Pair::start(MAIN).await;
    let old = pair.source(CAMERAS[MAIN].0);
    let mut events = pair.engine.bus.get().unwrap().subscribe();
    pair.is_covered().await;
    pair.comes_back(SECOND).await;
    let late = || {
        use crate::engine::capture_rebind::bus_error::CaptureErrorRouter;
        CaptureErrorRouter::live(Arc::clone(&pair.engine.inner))
            .route(Some(old.upcast_ref()), "read failed")
    };
    assert!(late().is_none(), "that open is over");
    assert!(pair.has(MAIN));
    camera_pictures::arrives(pair.both()).await.unwrap();
    let mut lost = 0;
    while let Ok(event) = events.try_recv() {
        lost += usize::from(format!("{event:?}").contains("'front' unavailable"));
    }
    assert_eq!(lost, 1);
    pair.ends().await;
}

/// Discovery alone tells of the loss, as for a camera whose driver reports nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_main_camera_that_only_leaves_the_list_is_covered_in_the_graph() {
    if !draws_alone() {
        return;
    }
    let mut pair = Pair::start(SECOND).await;
    for _ in 0..2 {
        pair.plays(MAIN).await;
        camera_pictures::expect(vec![(1, Look::one(MAIN))]);
        pair.leaves_the_list(SECOND, vec![row(MAIN), microphone()]);
        assert_eq!(pair.goes_on().await, 0);
        camera_pictures::arrives(Look::one(MAIN)).await.unwrap();
        pair.comes_back(MAIN).await;
    }
    pair.ends().await;
}

/// The inset that fills the picture leaves the list too, and no error tells of that. The black graph follows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn both_cameras_that_only_leave_the_list_leave_one_black_graph() {
    if !draws_alone() {
        return;
    }
    let mut pair = Pair::start(MAIN).await;
    pair.is_covered().await;
    camera_pictures::expect(vec![(1, Look::BLACK)]);
    pair.leaves_the_list(SECOND, vec![microphone()]);
    assert_eq!(pair.goes_on().await, 1, "one black graph");
    camera_pictures::arrives(Look::BLACK).await.unwrap();
    assert_eq!(pair.goes_on().await, 0, "it stays");
    pair.engine.stop(None).await.unwrap();
}

/// The HDMI signal of the main camera changes, so it is opened again. The inset fills the picture meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_main_camera_with_a_new_signal_is_covered_in_the_graph() {
    if !draws_alone() {
        return;
    }
    let mut pair = Pair::start(MAIN).await;
    let graph = pair.graph();
    pair.plays(SECOND).await;
    camera_pictures::expect(vec![(1, Look::one(SECOND))]);
    pair.has_a_new_signal(MAIN);
    pair.engine.capture_rebind_tick();
    assert!(pair.has(MAIN), "same-tick rejoin after the signal change");
    let name = CAMERAS[SECOND].0.to_owned();
    assert_eq!(pair.tells(), (name.clone(), true, vec![name]));
    camera_pictures::arrives(Look::one(SECOND)).await.unwrap();
    camera_pictures::expect(vec![(1, Look::one(SECOND)), (2, pair.both())]);
    assert_eq!(pair.goes_on().await, 0, "nothing is rebuilt");
    camera_pictures::arrives(pair.both()).await.unwrap();
    assert_eq!(pair.graph(), graph);
    pair.ends().await;
}

/// The main camera comes back under another number. Viewers do not see that, and the settings follow it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_main_camera_with_a_new_number_comes_back_behind_the_cover() {
    if !draws_alone() {
        return;
    }
    let mut pair = Pair::start(MAIN).await;
    pair.is_covered().await;
    camera_pictures::expect(vec![(1, Look::one(SECOND)), (2, pair.both())]);
    plug_in_all();
    let moved = DiscoveredDevice {
        id: "moved".into(),
        ..row(MAIN)
    };
    pair.lists(vec![moved, row(SECOND), microphone()]);
    let is_open = || {
        let inner = pair.engine.inner.lock();
        let mut legs = inner.session.as_ref().unwrap().legs.iter();
        legs.any(|leg| leg.id == "moved")
    };
    pair.runs_while(|| !is_open()).await;
    assert_eq!(pair.tells().0, CAMERAS[SECOND].0, "it is still hidden");
    pair.runs_while(|| pair.tells().1).await;
    camera_pictures::arrives(pair.both()).await.unwrap();
    assert_eq!(pair.tells().0, "moved");
    assert_eq!(pair.settings().input_id.as_deref(), Some("moved"));
    pair.ends().await;
}

/// What the compositor cannot cover, or the inset. The layout waits two seconds then, and gets a new graph.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Why {
    /// The inset had stopped before.
    Stalled,
    /// Viewers are not meant to see the inset.
    Transparent,
    /// The compositor fails, and not the camera.
    Fault,
}

async fn takes_a_new_graph(why: Why) {
    let mut pair = Pair::start(MAIN).await;
    pair.plays(SECOND).await;
    let left = vec![row(SECOND), microphone()];
    match why {
        Why::Stalled => {
            SILENT.lock().push(CAMERAS[SECOND].0.into());
            // Pictures count as fresh for 200 ms.
            tokio::time::sleep(Duration::from_millis(600)).await;
            pair.unplug(MAIN, left);
        }
        Why::Transparent => {
            {
                let mut inner = pair.engine.inner.lock();
                let layout = inner.session.as_mut().unwrap().composition.as_mut();
                let layout = layout.unwrap();
                let mut config = layout.config().clone();
                config.alpha = Some(0.0);
                layout.commit(config);
            }
            pair.unplug(MAIN, left);
        }
        Why::Fault => {
            let compositor = pair.graph().by_name(VIDEO_COMPOSITOR_NAME).unwrap();
            gst::element_error!(compositor, gst::StreamError::Failed, ("refused"));
        }
    }
    pair.is_down().await;
    let since = {
        let inner = pair.engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        session.composition.as_ref().unwrap().down_since()
    };
    pair.engine.composition_suspend_tick();
    if since.expect("it is a fault").elapsed() < Duration::from_secs(2) {
        assert!(pair.engine.inner.lock().intent.pending.is_none(), "{why:?}");
    }
    if why == Why::Fault {
        // That camera is still there, and the layout tries it again at once.
        pair.engine.stop(None).await.unwrap();
        return;
    }
    SILENT.lock().clear();
    camera_pictures::expect_anew(vec![(1, Look::one(SECOND))]);
    assert_eq!(pair.goes_on().await, 1, "{why:?}");
    camera_pictures::arrives(Look::one(SECOND)).await.unwrap();
    pair.is_complete_again(SECOND, 1).await;
    pair.ends().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stalled_inset_does_not_fill_the_picture() {
    if draws_alone() {
        takes_a_new_graph(Why::Stalled).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transparent_inset_does_not_fill_the_picture() {
    if draws_alone() {
        takes_a_new_graph(Why::Transparent).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_compositor_error_is_no_lost_camera() {
    if draws_alone() {
        takes_a_new_graph(Why::Fault).await;
    }
}

/// The compositor fails while the inset fills the picture. That takes a new graph, and the pair comes back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_compositor_error_under_the_cover_takes_one_new_graph() {
    if !draws_alone() {
        return;
    }
    let mut pair = Pair::start(MAIN).await;
    pair.is_covered().await;
    pair.has_a_compositor_error().await;
    assert_eq!(pair.goes_on().await, 1, "one graph for the cover");
    camera_pictures::arrives(Look::one(SECOND)).await.unwrap();
    pair.is_complete_again(SECOND, 1).await;
    pair.is_covered().await;
    pair.ends().await;
}

/// The new graph after such an error gets no picture either, though the inset has just passed its check.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_graph_after_a_compositor_error_that_gets_no_picture_still_waits_for_the_pair() {
    if !draws_alone() {
        return;
    }
    let mut pair = Pair::start(MAIN).await;
    pair.is_covered().await;
    camera_pictures::expect(vec![(1, Look::BLACK)]);
    falls_silent_at(2);
    pair.has_a_compositor_error().await;
    is_black_until_the_inset_sends(pair, 2).await;
}

/// The same, but the compositor fails while both cameras are on air. So nothing waits for the pair yet.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_compositor_error_before_any_cover_still_waits_for_the_pair() {
    if !draws_alone() {
        return;
    }
    let pair = Pair::start(MAIN).await;
    pair.plays(SECOND).await;
    // The compositor of this test still works after its error, and may show the inset until the new graph.
    camera_pictures::expect(vec![(1, Look::one(SECOND)), (2, Look::BLACK)]);
    OPENED.lock().clear();
    falls_silent_at(2);
    // The layout closes its main camera then, though that one is all right.
    pair.has_a_compositor_error().await;
    assert!(!pair.tells().1, "nothing waits yet");
    pair.leaves_the_list(MAIN, vec![row(SECOND), microphone()]);
    is_black_until_the_inset_sends(pair, 2).await;
}

/// A setting is changed while the inset fills the picture. That takes a new graph, and if it is refused the
/// inset is on air again. The pair comes back in both cases.
async fn is_changed(refused: bool) {
    let mut pair = Pair::start(MAIN).await;
    pair.is_covered().await;
    if refused {
        pair.refuses_a_change().await;
    } else {
        let phase = change(&pair.engine, edit()).await;
        assert_eq!(phase, ConfigChangePhase::Applied);
        camera_pictures::arrives(Look::one(SECOND)).await.unwrap();
    }
    assert!(pair.tells().1, "the pair is still wanted");
    assert_eq!(pair.goes_on().await, 0);
    pair.is_complete_again(SECOND, 1).await;
    pair.is_covered().await;
    pair.ends().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_under_the_cover_keeps_the_inset_on_air() {
    if draws_alone() {
        is_changed(false).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_change_under_the_cover_goes_back_to_the_inset() {
    if draws_alone() {
        is_changed(true).await;
    }
}

/// The operator changes the inset. The main camera drops before the new one has sent a picture, or right after.
async fn changes_the_inset(is_in_time: bool) {
    SPARE.set(()).unwrap();
    let pair = Pair::start(MAIN).await;
    {
        let mut inner = pair.engine.inner.lock();
        let layout = inner.session.as_mut().unwrap().composition.as_mut();
        layout.unwrap().property_writes = Some(Arc::default());
    }
    let all = vec![row(MAIN), row(SECOND), row(THIRD), microphone()];
    pair.lists(all.clone());
    let graph = pair.graph();
    let (new, cover) = if is_in_time {
        (Some(THIRD), THIRD)
    } else {
        // The check sees pictures. The open in the layout does not.
        let third = || CAMERAS[THIRD].0.to_owned();
        let silent = Box::new(move || SILENT.lock().push(third()));
        AT_OPEN.lock().push((third(), 2, silent));
        (Some(SECOND), SECOND)
    };
    let now = Look {
        main: Some(MAIN),
        inset: new,
    };
    let inset = json!({"composition": {"secondary_input_id": "third", "layout": "pip-top-right"}});
    let engine = Arc::clone(&pair.engine);
    let asked = tokio::spawn(async move { change(&engine, inset).await });
    if is_in_time {
        camera_pictures::expect(vec![(1, pair.both()), (2, now)]);
        assert_eq!(asked.await.unwrap(), ConfigChangePhase::Applied);
        camera_pictures::arrives(now).await.unwrap();
        pair.plays(cover).await;
        camera_pictures::expect(vec![(1, Look::one(cover))]);
        pair.unplug(MAIN, all[1..].to_vec());
    } else {
        let waits = || {
            let inner = pair.engine.inner.lock();
            let layout = inner.session.as_ref().unwrap().composition.as_ref();
            layout.is_some_and(|own| own.incoming.is_some())
        };
        let opens = async {
            while !waits() {
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), opens)
            .await
            .expect("the new inset is opened");
        camera_pictures::expect(vec![(1, Look::one(cover))]);
        pair.unplug(MAIN, all[1..].to_vec());
        assert_eq!(asked.await.unwrap(), ConfigChangePhase::Reverted);
    }
    camera_pictures::arrives(Look::one(cover)).await.unwrap();
    pair.engine.settled_rebind_tick();
    assert_eq!(pair.graph(), graph, "nothing was rebuilt");
    let name = CAMERAS[cover].0.to_owned();
    assert_eq!(pair.tells(), (name.clone(), true, vec![name]));
    camera_pictures::expect(vec![(1, Look::one(cover)), (2, now)]);
    plug_in_all();
    // It has a new USB number now, as after any unplug.
    pair.lists(vec![row(MAIN), row(SECOND), row(THIRD), microphone()]);
    pair.runs_while(|| pair.tells().1).await;
    camera_pictures::arrives(now).await.unwrap();
    assert_eq!(pair.graph(), graph);
    pair.ends().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_camera_that_became_the_inset_on_air_fills_the_picture() {
    if draws_alone() {
        changes_the_inset(true).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_main_camera_lost_during_an_inset_change_leaves_the_old_inset() {
    if draws_alone() {
        changes_the_inset(false).await;
    }
}

/// The inset that fills the picture is the main camera after a Switch, so the one that is missing is the inset.
fn is_led_by_the_inset(pair: &Pair) {
    let name = CAMERAS[SECOND].0.to_owned();
    assert_eq!(pair.tells(), (name.clone(), false, vec![name]));
    let inner = pair.engine.inner.lock();
    assert!(inner.covering_layout(), "the pair is still wanted");
    let lost = inner.session.as_ref().unwrap().cameras.lost();
    assert_eq!(lost, [CAMERAS[MAIN].0]);
}

/// Picking the camera that leads already is no new decision. The pair stays wanted and comes back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn picking_the_camera_that_leads_once_more_changes_nothing() {
    if !draws_alone() {
        return;
    }
    let mut pair = Pair::start(MAIN).await;
    pair.is_covered().await;
    let graph = pair.graph();
    switch(&pair.engine, CAMERAS[SECOND].0).await;
    is_led_by_the_inset(&pair);
    let set = pair.settings();
    switch(&pair.engine, CAMERAS[SECOND].0).await;
    is_led_by_the_inset(&pair);
    assert_eq!((pair.settings(), pair.graph()), (set, graph));

    pair.main = SECOND;
    pair.is_complete_again(SECOND, 1).await;
    pair.ends().await;
}

/// After a Switch under the cover the saved pair starts in its new order.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_switched_pair_starts_in_its_new_order() {
    if !draws_alone() {
        return;
    }
    let mut pair = Pair::start(MAIN).await;
    pair.is_covered().await;
    switch(&pair.engine, CAMERAS[SECOND].0).await;
    is_led_by_the_inset(&pair);
    let set = pair.settings();
    assert_eq!(set.input_id.as_deref(), Some(CAMERAS[SECOND].0));
    let inset = set.composition.as_ref().unwrap();
    assert_eq!(inset.secondary_input_id, CAMERAS[MAIN].0);
    pair.engine.stop(None).await.unwrap();

    pair.main = SECOND;
    plug_in_all();
    pair.lists(vec![row(MAIN), row(SECOND), microphone()]);
    // The format that was set is for the other camera. With it a Start is refused, and says so.
    let refused = pair.engine.start(set.clone()).await.unwrap_err();
    let reason = refused.to_string();
    assert!(reason.contains("input-format-unsupported"), "{reason}");
    // CeraUI saves a mode of the camera that leads now when the operator switches to it.
    let mut saved = serde_json::to_value(&set).unwrap();
    saved["pipeline"] = json!("usb_mjpeg");
    saved["input_mode"] = json!("mjpeg");
    saved["framerate"] = json!(60);
    // A receiver takes one stream.
    pair.receiver = Receiver::listen();
    saved["srt"]["port"] = json!(pair.receiver.port);
    camera_pictures::expect_anew(vec![(1, pair.both())]);
    let saved = serde_json::from_value(saved).unwrap();
    pair.engine.start(saved).await.unwrap();
    camera_pictures::arrives(pair.both()).await.unwrap();
    pair.engine.stop(None).await.unwrap();
}

/// Stop does not wait for the camera that is away, nor for one that is just being opened behind the cover.
async fn stops(opens: bool) {
    let mut pair = Pair::start(MAIN).await;
    pair.is_covered().await;
    let graph = pair.graph();
    let mut tick = None;
    if opens {
        // The check sees pictures. The open behind the cover does not.
        let front = || CAMERAS[MAIN].0.to_owned();
        let silent = Box::new(move || SILENT.lock().push(front()));
        AT_OPEN.lock().push((front(), 2, silent));
        plug_in_all();
        pair.lists(vec![row(MAIN), row(SECOND), microphone()]);
        let engine = Arc::clone(&pair.engine);
        tick = Some(std::thread::spawn(move || engine.capture_rebind_tick()));
        let compositor = graph.by_name(VIDEO_COMPOSITOR_NAME).unwrap();
        let opening = async {
            while compositor.static_pad("sink_0").is_none() {
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), opening)
            .await
            .expect("the main camera is opened");
    }
    let ended = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&ended);
    let sink = {
        let inner = pair.engine.inner.lock();
        let session = inner.session.as_ref().unwrap();
        session.program_sink.static_pad("sink").unwrap()
    };
    sink.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        let ends = info
            .event()
            .is_some_and(|own| own.type_() == gst::EventType::Eos);
        seen.fetch_or(ends, Ordering::SeqCst);
        gst::PadProbeReturn::Ok
    })
    .unwrap();
    pair.engine.stop(None).await.unwrap();
    assert!(ended.load(Ordering::SeqCst), "the program ends as a whole");
    assert_eq!(graph.current_state(), gst::State::Null);
    if let Some(tick) = tick {
        tick.join().unwrap();
    }
    camera_pictures::none_was_wrong().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_ends_the_cover() {
    if draws_alone() {
        stops(false).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_ends_the_cover_while_the_main_camera_is_opened() {
    if draws_alone() {
        stops(true).await;
    }
}

/// Stop the bus worker between recording a loss and running its close. The camera is still listed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_main_camera_is_not_opened_again_while_it_is_being_closed() {
    use crate::engine::capture_rebind::CameraEdits;
    use crate::engine::composition::Cover;

    if !draws_alone() {
        return;
    }
    let mut pair = Pair::start(MAIN).await;
    pair.plays(SECOND).await;
    let engine = &pair.engine;
    let mut edits = CameraEdits::default();
    {
        let mut inner = engine.inner.lock();
        let session = inner.session.as_mut().unwrap();
        session.set_cover(Cover::On);
        session.plan_degrade(CAMERAS[MAIN].0, &mut edits);
        inner.settle_cover();
    }
    OPENED.lock().clear();
    let mut closing = Some(edits);
    let mut passes = 0;
    engine.settle_rebind_with(|| {
        passes += 1;
        if let Some(edits) = closing.take() {
            assert_eq!(opened(MAIN), 0, "opened before its close");
            assert!(!engine.camera_held(&row(MAIN)));
            {
                let inner = engine.inner.lock();
                let ctx = inner.session.as_ref().unwrap().rebind.as_ref().unwrap();
                assert!(ctx.lanes.values().all(|lane| lane.fast_attempts == 0));
                assert_eq!(ctx.capture_causes.get(CAMERAS[MAIN].0), None);
            }
            // Finish after the pass skipped this camera, before the helper looks again.
            camera_pictures::expect(vec![(1, Look::one(SECOND))]);
            edits.run(Some(&engine.kept_capture), None);
        }
    });
    assert_eq!(passes, 2);
    assert!(pair.has(MAIN), "first pass after the close must rejoin");
    assert_eq!([opened(MAIN), opened(SECOND)], [2, 0]);
    pair.is_complete_again(SECOND, 0).await;
    pair.ends().await;
}

/// The driver of the lost main camera does not let go of it, however long the inset covers and though the
/// camera is plugged in again. That keeps only this camera from the next stream, and neither Stop nor Start.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_cover_over_a_camera_that_never_closed_holds_neither_stop_nor_start() {
    if !draws_alone() {
        return;
    }
    let mut pair = Pair::start(MAIN).await;
    let (let_go, hangs) = std::sync::mpsc::channel::<()>();
    let hang = Box::new(move || {
        let _ = hangs.recv();
    });
    AT_CLOSE.lock().push((CAMERAS[MAIN].0.into(), hang));
    pair.is_covered().await;
    let is_held = async {
        while !pair.engine.camera_held(&row(MAIN)) {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), is_held)
        .await
        .expect("the engine knows that it is not closed");
    plug_in_all();
    pair.lists(vec![row(MAIN), row(SECOND), microphone()]);
    assert_eq!(pair.goes_on().await, 0, "the inset stays on air");
    assert_eq!(pair.tells().0, CAMERAS[SECOND].0);
    let mut saved = serde_json::to_value(pair.settings()).unwrap();

    let ended = pair.engine.stop(None).await;
    ended.expect("Stop ends without the lost camera");
    assert!(pair.engine.camera_held(&row(MAIN)));
    assert!(!pair.engine.camera_held(&row(SECOND)));
    let long_after = pair.engine.now_ms() + 26_000;
    assert!(pair.engine.watchdog_healthy_at(long_after));

    pair.receiver = Receiver::listen();
    saved["srt"]["port"] = json!(pair.receiver.port);
    let start = |set: &Value| {
        let set = serde_json::from_value(set.clone()).unwrap();
        pair.engine.start(set)
    };
    let refused = start(&saved).await.unwrap_err();
    let EngineError::CaptureUnavailable { capture_causes, .. } = &refused else {
        panic!("{refused}");
    };
    let causes = capture_causes.iter().map(|own| (&*own.device, own.cause));
    assert_eq!(
        causes.collect::<Vec<_>>(),
        [(CAMERAS[MAIN].0, CaptureCause::DeviceBusy)]
    );

    let alone = json!({
        "pipeline": "usb_mjpeg", "input_mode": "mjpeg", "framerate": 60,
        "input_id": CAMERAS[SECOND].0, "composition": null,
    });
    saved
        .as_object_mut()
        .unwrap()
        .extend(alone.as_object().unwrap().clone());
    camera_pictures::expect_anew(vec![(1, Look::one(SECOND))]);
    start(&saved).await.unwrap();
    camera_pictures::arrives(Look::one(SECOND)).await.unwrap();
    assert_eq!(opened(MAIN), 0, "it was never opened twice");

    let_go.send(()).unwrap();
    pair.engine.kept_capture.workers_finished();
    assert!(!pair.engine.camera_held(&row(MAIN)), "it is free again");
    pair.engine.stop(None).await.unwrap();
}
