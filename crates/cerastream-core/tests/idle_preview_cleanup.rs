//! C3 ownership regression: real GStreamer transitions, no capture hardware.
#![cfg(all(feature = "gst", feature = "preview"))]

use std::cell::RefCell;
use std::sync::mpsc;
use std::time::Duration;

use cerastream_core::graph::GraphSpec;
use cerastream_core::preview::IdlePreviewPipeline;
use gst::prelude::*;
use gstreamer as gst;
use parking_lot::Mutex;

const CYCLES: usize = 20;
const BOUND: Duration = Duration::from_secs(2);

struct ExitProbe(mpsc::Sender<()>, mpsc::Receiver<()>);

impl Drop for ExitProbe {
    fn drop(&mut self) {
        // Widen only the native thread-exit window, after the NULL call returned.
        // A successful cleanup must join rather than just receive its result.
        let _ = self.1.recv_timeout(Duration::from_millis(50));
        self.0.send(()).expect("exit observer remains alive");
    }
}

thread_local! {
    static EXIT_PROBE: RefCell<Option<ExitProbe>> = const { RefCell::new(None) };
}

#[test]
fn acknowledged_idle_cleanup_joins_the_worker_on_every_cycle() {
    gst::init().expect("GStreamer");
    let mut unjoined = 0;
    let mut retained_cycles = 0;
    for cycle in 1..=CYCLES {
        // Given a real pipeline and an observer of the NULL worker's thread exit.
        let idle = IdlePreviewPipeline::realize(&GraphSpec::new()).expect("realize");
        idle.pipeline().set_auto_flush_bus(false);
        idle.pipeline().set_state(gst::State::Ready).expect("READY");
        idle.pipeline().bus().expect("bus").set_flushing(true);
        idle.pipeline().bus().expect("bus").set_flushing(false);
        let weak = idle.pipeline().downgrade();
        let (exit_tx, exit_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let probe = Mutex::new(Some(ExitProbe(exit_tx, release_rx)));
        idle.pipeline()
            .bus()
            .expect("bus")
            .set_sync_handler(move |_, msg| {
                if let gst::MessageView::StateChanged(state) = msg.view() {
                    if state.current() == gst::State::Null {
                        EXIT_PROBE.with(|slot| *slot.borrow_mut() = probe.lock().take());
                    }
                }
                gst::BusSyncReply::Drop
            });

        let (final_tx, final_rx) = mpsc::channel();
        idle.pipeline().add_weak_ref_notify(move || {
            let _ = final_tx.send(());
        });
        // When explicit stop + Drop or implicit Drop ends this cycle, then the
        // cleanup worker and its pipeline reference must both be released.
        if cycle % 2 == 0 {
            assert!(idle.stop_bounded(BOUND));
        }
        drop(idle);
        let joined = exit_rx.try_recv().is_ok();
        let retained = weak.upgrade().is_some();
        if !joined {
            unjoined += 1;
            let _ = release_tx.send(());
            exit_rx.recv_timeout(BOUND).expect("fixture worker exits");
        }
        retained_cycles += usize::from(retained);
        eprintln!(
            "cycle={cycle} unjoined_worker={} retained_pipeline={retained}",
            !joined
        );
        final_rx
            .recv_timeout(BOUND)
            .expect("fixture pipeline finalized");
    }
    assert_eq!(
        unjoined, 0,
        "successful NULL acknowledgements left workers alive"
    );
    assert_eq!(retained_cycles, 0, "Drop returned before pipeline release");
}

#[test]
fn timed_out_idle_cleanup_reuses_one_worker_on_every_cycle() {
    gst::init().expect("GStreamer");
    let mut multiplied = 0;
    for cycle in 1..=CYCLES {
        // Given a real NULL transition held inside its bus callback, not a fake stop.
        let idle = IdlePreviewPipeline::realize(&GraphSpec::new()).expect("realize");
        idle.pipeline().set_auto_flush_bus(false);
        idle.pipeline().set_state(gst::State::Ready).expect("READY");
        idle.pipeline().bus().expect("bus").set_flushing(true);
        idle.pipeline().bus().expect("bus").set_flushing(false);
        let weak = idle.pipeline().downgrade();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let gate = Mutex::new(Some(release_rx));
        idle.pipeline()
            .bus()
            .expect("bus")
            .set_sync_handler(move |_, msg| {
                if let gst::MessageView::StateChanged(state) = msg.view() {
                    if state.current() == gst::State::Null {
                        let receiver = gate.lock().take();
                        if let Some(rx) = receiver {
                            entered_tx.send(()).expect("observer");
                            rx.recv_timeout(BOUND).expect("release blocked NULL");
                        }
                    }
                }
                gst::BusSyncReply::Drop
            });
        assert!(!idle.stop_bounded(Duration::from_millis(10)));
        entered_rx.recv_timeout(BOUND).expect("NULL entered");
        let refs = idle.pipeline().ref_count();

        // When the caller retries the same timed-out release, it must not clone
        // the pipeline into another detached worker waiting on its state lock.
        for _ in 0..3 {
            assert!(!idle.stop_bounded(Duration::from_millis(10)));
        }
        let extra_refs = idle.pipeline().ref_count().saturating_sub(refs);
        multiplied += usize::from(extra_refs != 0);
        release_tx.send(()).expect("release");
        assert!(idle.stop_bounded(BOUND));
        // Observe finalization even on the buggy arm, to clean up before reporting.
        let (final_tx, final_rx) = mpsc::channel();
        idle.pipeline().add_weak_ref_notify(move || {
            let _ = final_tx.send(());
        });
        drop(idle);
        final_rx
            .recv_timeout(BOUND)
            .expect("all pipeline owners released");
        assert!(weak.upgrade().is_none());
        eprintln!("cycle={cycle} extra_worker_pipeline_refs={extra_refs} retained_pipeline=0");
    }
    assert_eq!(
        multiplied, 0,
        "retries multiplied workers holding the same pipeline"
    );
}

#[test]
fn idle_cleanup_is_rearmed_when_a_stopped_pipeline_plays_again() {
    gst::init().expect("GStreamer");
    // Given a pipeline whose previous cleanup has already completed.
    let idle = IdlePreviewPipeline::realize(&GraphSpec::new()).expect("realize");
    for cycle in 1..=CYCLES {
        // When it is played and stopped again, then NULL is not a stale verdict.
        idle.play().expect("PLAYING");
        assert!(idle.stop_bounded(BOUND));
        assert_eq!(
            idle.pipeline().current_state(),
            gst::State::Null,
            "cycle {cycle}"
        );
    }
}
