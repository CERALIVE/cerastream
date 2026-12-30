//! Read the program, not the camera counter: a blocked leg can stop that counter too.
use super::*;
use parking_lot::Mutex;

#[derive(Default)]
struct Trace {
    frames: Vec<([Option<usize>; 2], usize)>,
    last_input: Option<gst::ClockTime>,
    unlinked: Option<usize>,
    withdrawn: usize,
    relinked: Option<usize>,
}

#[derive(Default)]
pub(super) struct Motion(Arc<Mutex<Trace>>);

impl Motion {
    pub(super) async fn watch(engine: &Engine, pad: &gst::Pad) -> Self {
        let motion = Self::default();
        let old = pad.peer().unwrap();
        let input = motion.0.clone();
        let (sent, seen) = tokio::sync::oneshot::channel();
        let sent = Mutex::new(Some(sent));
        let peer = old.downgrade();
        pad.add_probe(gst::PadProbeType::BUFFER, move |sink, info| {
            if sink.peer() == peer.upgrade() {
                let mut trace = input.lock();
                if trace.unlinked.is_none() {
                    trace.last_input = info.buffer().and_then(|b| b.pts());
                }
                drop(trace);
                let first = sent.lock().take();
                if let Some(tx) = first {
                    let _ = tx.send(());
                }
            }
            gst::PadProbeReturn::Ok
        })
        .unwrap();
        let hold = motion.0.clone();
        old.connect_unlinked(move |_, _| {
            let mut t = hold.lock();
            let at = t.frames.len();
            t.unlinked.get_or_insert(at);
        });
        let undo = motion.0.clone();
        old.connect_linked(move |_, _| {
            let mut t = undo.lock();
            t.relinked = Some(t.frames.len());
        });
        let encoder = engine
            .inner
            .lock()
            .session
            .as_ref()
            .unwrap()
            .encoder
            .clone()
            .unwrap();
        let output = motion.0.clone();
        encoder
            .static_pad("sink")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |sink, info| {
                if let (Some(caps), Some(buffer)) = (sink.current_caps(), info.buffer()) {
                    let (_, marks) = camera_pictures::regions(&caps, buffer);
                    output
                        .lock()
                        .frames
                        .push((marks, camera_pictures::sent(SECOND)));
                }
                gst::PadProbeReturn::Ok
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), seen)
            .await
            .unwrap()
            .unwrap();
        motion
    }

    pub(super) fn withdrawn(&self) {
        let mut t = self.0.lock();
        t.withdrawn = t.frames.len();
    }

    pub(super) fn check(&self) {
        let t = self.0.lock();
        let start = t.unlinked.unwrap();
        let end = t.relinked.unwrap_or(t.frames.len());
        let during = &t.frames[t.withdrawn..end];
        println!(
            "Inset motion: last rear input {:?}, unlink {start}, loss {}, relink {:?}, total {}",
            t.last_input,
            t.withdrawn,
            t.relinked,
            t.frames.len()
        );
        for (i, (marks, sent)) in t.frames.iter().enumerate() {
            println!(
                "Inset motion: output {i}, front {:?}, rear {:?}, rear sent {sent}",
                marks[0], marks[1]
            );
        }
        assert!(t.last_input.is_some() && start <= t.withdrawn && t.relinked.is_none());
        let limit = camera_pictures::REPEATS;
        assert!(
            during.len() > limit,
            "main program stalled while replacement was withheld"
        );
        for window in during.windows(limit + 1) {
            assert!(window.iter().all(|(marks, _)| marks[0].is_some()));
            assert!(
                window.iter().any(|(marks, _)| marks[0] != window[0].0[0]),
                "front froze"
            );
        }
        assert!(
            t.frames[t.withdrawn + limit..]
                .iter()
                .all(|(marks, _)| marks[1].is_none()),
            "lost rear still visible after {limit} composed pictures"
        );
    }
}
