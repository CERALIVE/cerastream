use super::*;
use cerastream_core::graph::{ElementSpec, GraphSpec, Role};
use gst::prelude::*;
use gstreamer as gst;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::mpsc;

mod recovery;

const FIXTURE_BOUND: Duration = Duration::from_secs(15);

#[derive(Default)]
struct Wedges {
    releases: Vec<mpsc::Sender<()>>,
    finalized: Vec<mpsc::Receiver<()>>,
    pipelines: Vec<gst::glib::WeakRef<gst::Pipeline>>,
    sockets: Vec<PathBuf>,
    tasks: Vec<PathBuf>,
}

impl Wedges {
    fn build(&mut self) -> IdlePreviewPipeline {
        let mut spec = GraphSpec::new();
        let src = spec.push(ElementSpec::new("videotestsrc").prop("is-live", "true"));
        let sink = spec.push(
            ElementSpec::new("appsink")
                .named("appsink", Role::ProgramSink)
                .prop("sync", "false"),
        );
        spec.link(src, sink);
        let pipeline = IdlePreviewPipeline::realize(&spec).expect("fixture pipeline");
        let (release, wait) = mpsc::channel();
        let (entered, ready) = mpsc::channel();
        let gate = Mutex::new(Some(wait));
        // A real resource held by the streaming callback, not an abandonment counter.
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("fixture socket");
        self.sockets.push(
            std::fs::read_link(format!("/proc/self/fd/{}", socket.as_raw_fd()))
                .expect("socket inode"),
        );
        pipeline.sink().expect("appsink").set_callbacks(
            gstreamer_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let _ = &socket;
                    let _sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let wait = gate.lock().take();
                    if let Some(wait) = wait {
                        entered
                            .send(std::fs::read_link("/proc/thread-self").expect("stream task"))
                            .expect("fixture entered");
                        let _ = wait.recv();
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        let (final_tx, final_rx) = mpsc::channel();
        pipeline.pipeline().add_weak_ref_notify(move || {
            let _ = final_tx.send(());
        });
        self.releases.push(release);
        self.finalized.push(final_rx);
        self.pipelines.push(pipeline.pipeline().downgrade());
        pipeline.play().expect("fixture PLAYING");
        self.tasks.push(
            ready
                .recv_timeout(FIXTURE_BOUND)
                .expect("streaming callback entered"),
        );
        pipeline
    }

    fn observe(&self, cycle: usize) -> usize {
        let sockets = std::fs::read_dir("/proc/self/fd")
            .expect("fd table")
            .filter_map(Result::ok)
            .filter_map(|fd| std::fs::read_link(fd.path()).ok())
            .filter(|target| self.sockets.contains(target))
            .count();
        let tasks: Vec<_> = self
            .tasks
            .iter()
            .map(|task| {
                let path = PathBuf::from("/proc").join(task);
                (
                    std::fs::read_to_string(path.join("comm")).unwrap_or_default(),
                    std::fs::read_to_string(path.join("wchan")).unwrap_or_default(),
                )
            })
            .collect();
        eprintln!(
            "idle-wedge cycle={cycle} built={} retained={} sockets={sockets} tasks={tasks:?}",
            self.pipelines.len(),
            self.pipelines
                .iter()
                .filter(|p| p.upgrade().is_some())
                .count()
        );
        sockets
    }

    fn release(&mut self) {
        self.releases.clear();
    }

    fn await_finalization(&self) {
        for final_rx in &self.finalized {
            final_rx
                .recv_timeout(FIXTURE_BOUND)
                .expect("fixture finalized");
        }
    }
}

impl Drop for Wedges {
    fn drop(&mut self) {
        self.release();
    }
}

fn wedged_director() -> (SharedPreviewLeg, Arc<Mutex<Wedges>>) {
    gst::init().expect("GStreamer");
    let fixtures = Arc::new(Mutex::new(Wedges::default()));
    let build = Arc::clone(&fixtures);
    let leg = SharedPreviewLeg::new();
    leg.set_idle_builder(Box::new(move |_| {
        IdleBuildOutcome::Built(build.lock().build(), None)
    }));
    assert_eq!(
        leg.activate(Some("wedged-video")),
        PreviewActivation::Active
    );
    (leg, fixtures)
}

#[test]
fn unreleased_idle_preview_is_bounded_across_failed_start_rollbacks() {
    // Given a real streaming task that cannot leave its callback until released.
    let (leg, fixtures) = wedged_director();
    let mut failures = Vec::new();
    // When three starts fail their capture handoff and run the real rollback path.
    for cycle in 1..=3 {
        failures.push(leg.enter_session());
        leg.leave_session();
        fixtures.lock().observe(cycle);
    }
    let built = fixtures.lock().pipelines.len();
    fixtures.lock().release();
    drop(leg);
    fixtures.lock().await_finalization();
    // Then no retry constructs another graph over an unresolved capture lease.
    assert!(
        failures.iter().all(Result::is_err),
        "every start must fail closed"
    );
    assert_eq!(
        built, 1,
        "unresolved release must block every replacement pipeline"
    );
}

#[test]
fn unreleased_vanished_preview_blocks_redials_and_stream_handoff() {
    // Given the same wedged target returning after each registry disappearance.
    let (leg, fixtures) = wedged_director();
    let mut sockets = Vec::new();
    let mut handoffs = Vec::new();
    // When vanish/re-dial repeats, both idle and program opens must stay fenced.
    for cycle in 1..=3 {
        leg.release_vanished_idle(&[]);
        handoffs.push(leg.enter_session());
        leg.leave_session();
        leg.activate(Some("wedged-video"));
        sockets.push(fixtures.lock().observe(cycle));
    }
    let built = fixtures.lock().pipelines.len();
    fixtures.lock().release();
    drop(leg);
    fixtures.lock().await_finalization();
    // Then the retained resource count is constant and no handoff succeeded.
    assert_eq!(sockets, vec![1; 3], "real socket count must remain bounded");
    assert_eq!(built, 1);
    assert!(
        handoffs.iter().all(Result::is_err),
        "vanish is not a release acknowledgement"
    );
}

#[test]
fn timed_out_preview_cannot_be_forgotten_by_a_second_start() {
    // Given an unresolved release followed by a builder that would refuse EBUSY.
    let (leg, fixtures) = wedged_director();
    leg.set_idle_builder(Box::new(|_| {
        IdleBuildOutcome::Failed(PreviewSourceFailure::DeviceBusy)
    }));
    // When the first failed start rolls back and the operator retries.
    let first = leg.enter_session();
    leg.leave_session();
    let second = leg.enter_session();
    fixtures.lock().release();
    drop(leg);
    fixtures.lock().await_finalization();
    // Then failure to construct a replacement cannot erase the outstanding lease.
    assert_eq!(first, Err(CaptureLeaseError::PreviewEncoderBusy));
    assert_eq!(second, Err(CaptureLeaseError::PreviewEncoderBusy));
}
