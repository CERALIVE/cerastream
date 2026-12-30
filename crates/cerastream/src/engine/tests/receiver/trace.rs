use super::*;

pub(super) struct Probe(gst::Pad, Option<gst::PadProbeId>);

impl Drop for Probe {
    fn drop(&mut self) {
        self.0.remove_probe(self.1.take().unwrap());
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Frame {
    pub(super) tag: Option<(usize, usize)>,
    pub(super) pts: Option<u64>,
    pub(super) time: Instant,
}

#[derive(Default)]
pub(super) struct Trace {
    pub(super) sources: [Vec<Frame>; 2],
    pub(super) input: Vec<Frame>,
}

#[derive(Default)]
pub(super) struct Feed {
    pub(super) trace: Mutex<Trace>,
    news: tokio::sync::Notify,
}

impl Feed {
    pub(super) fn observe(self: &Arc<Self>, pad: gst::Pad, source: Option<usize>) -> Probe {
        let feed = self.clone();
        let probe = pad
            .add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
                let time = Instant::now();
                let buffer = info.buffer();
                let tag = buffer.and_then(|b| match source {
                    Some(i) => camera_pictures::jpeg(i, b).map(|n| (i, n)),
                    None => camera_pictures::picture(pad.current_caps()?.as_ref(), b),
                });
                let pts = buffer.and_then(|b| b.pts()).map(|t| t.nseconds());
                let frame = Frame { time, tag, pts };
                let mut trace = feed.trace.lock();
                match source {
                    Some(i) => trace.sources[i].push(frame),
                    None => trace.input.push(frame),
                }
                drop(trace);
                feed.news.notify_one();
                gst::PadProbeReturn::Ok
            })
            .unwrap();
        Probe(pad, Some(probe))
    }

    pub(super) async fn until<T>(&self, phase: &str, ready: impl Fn(&Trace) -> Option<T>) -> T {
        self.poll(phase, || ready(&self.trace.lock())).await
    }

    // Do not hold the live observation lock while parsing a packet snapshot.
    pub(super) async fn poll<T>(&self, phase: &str, ready: impl Fn() -> Option<T>) -> T {
        let start = Instant::now();
        let result = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if let Some(value) = ready() {
                    break value;
                }
                self.news.notified().await;
            }
        })
        .await;
        let trace = self.trace.lock();
        eprintln!(
            "wait {phase} {:?} {} {} {}",
            start.elapsed(),
            trace.sources[0].len(),
            trace.sources[1].len(),
            trace.input.len()
        );
        result.expect("INCONCLUSIVE observation timeout")
    }
}
