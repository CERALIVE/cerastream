use super::*;

pub(super) struct Rig<'a> {
    pub engine: &'a Engine,
    pub receiver: &'a Receiver,
    pub epoch: Instant,
    pub at: usize,
}

pub(super) struct Window {
    pub generation: u64,
    pub range: std::ops::Range<usize>,
    pub rows: Vec<(usize, u64, Instant)>,
    pub arrived: Instant,
    pub cut: boundary::Cut,
}

#[derive(Debug, PartialEq)]
struct Graph {
    generation: u64,
    session: String,
    pipeline: gst::Pipeline,
    sources: [gst::Element; 2],
    encoder: gst::Element,
    sink: gst::Element,
}

#[path = "trace.rs"]
mod trace;
use trace::Feed;

impl Rig<'_> {
    fn graph(&self) -> Graph {
        let graph = {
            let inner = self.engine.inner.lock();
            let session = inner.session.as_ref().unwrap();
            assert_eq!(inner.state, StreamState::Streaming);
            assert_eq!(session.active, IDS[self.at]);
            let sources = [0, 1].map(|i| {
                let place = session.cameras.place(IDS[i]).unwrap();
                assert!(place.is_open());
                let camera = place.camera().unwrap();
                assert_eq!(camera.id, IDS[i]);
                assert_eq!(camera.serial.as_deref(), Some(["serial-A", "serial-B"][i]));
                eprintln!("open {} {} {:?}", inner.counter, camera.id, camera.serial);
                let mut legs = session
                    .legs
                    .iter()
                    .filter(|l| l.is_capture && l.id == IDS[i]);
                let src = legs.next().unwrap().elements[0].clone();
                assert!(legs.next().is_none());
                src
            });
            Graph {
                generation: inner.counter,
                session: session.session_id.clone(),
                pipeline: session.pipeline.clone(),
                sources,
                encoder: session.encoder.clone().unwrap(),
                sink: session.program_sink.clone(),
            }
        };
        for (i, src) in graph.sources.iter().enumerate() {
            assert_eq!(src.property::<String>("device"), IDS[i]);
            let caps = src.static_pad("src").unwrap().current_caps().unwrap();
            assert!(caps.is_fixed());
            let row = caps.structure(0).unwrap();
            let pair = (
                row.get::<i32>("width").unwrap(),
                row.get::<i32>("height").unwrap(),
            );
            let rate = row.get::<gst::Fraction>("framerate").unwrap();
            assert_eq!(row.name().as_str(), JPEG);
            assert_eq!(pair, [(1920, 1080), (1280, 720)][i]);
            assert!(
                rate == gst::Fraction::new(30, 1)
                    || (i == 0 && self.at == 1 && rate == gst::Fraction::new(25, 1))
            );
            eprintln!("pad {} {} {pair:?} {rate:?}", graph.generation, IDS[i]);
        }
        graph
    }

    pub(super) async fn window(&self, name: &str, fps: i32, size: &str) -> Window {
        let rate = u64::try_from(fps).unwrap();
        let graph = self.graph();
        eprintln!("graph {name} {graph:?}");
        let feed = Arc::new(Feed::default());
        let sources =
            [0, 1].map(|i| feed.observe(graph.sources[i].static_pad("src").unwrap(), Some(i)));
        let input = feed.observe(graph.encoder.static_pad("sink").unwrap(), None);
        let fence = camera_pictures::sent(self.at);
        let first = feed
            .until("settle", |trace| {
                let row = trace.input.last()?;
                let (camera, n) = row.tag?;
                (camera == self.at
                    && n >= fence
                    && trace.sources[camera]
                        .iter()
                        .any(|s| s.tag == row.tag && s.time <= row.time))
                .then(|| trace.input.len() - 1)
            })
            .await;
        if name == "before" {
            camera_pictures::none_was_wrong().unwrap();
        }
        let begin = Instant::now();
        let tap = self.receiver.begin(&graph.sink);
        let anchor = tokio::time::timeout(
            Duration::from_secs(2),
            feed.poll("tables", || {
                let raw = tap.snapshot();
                boundary::tables(&raw)
            }),
        )
        .await
        .expect("INCONCLUSIVE no complete table context");
        assert!(begin.elapsed() < Duration::from_secs(2));
        let baseline = feed.trace.lock().input.len();
        eprintln!(
            "begin {name} {} {fence} {first} {baseline}",
            begin.duration_since(self.epoch).as_nanos()
        );
        feed.until("collect", |t| {
            (t.input.len() >= baseline + 120).then_some(())
        })
        .await;
        // Preserve the old minimum. Finish the current PES and witness its
        // successor on the same sender before even requesting Apply or Stop.
        let threshold = Instant::now();
        let floor = tap.snapshot().len();
        assert!(floor >= 1316);
        let cut = tokio::time::timeout(
            Duration::from_secs(2),
            feed.poll("boundary", || {
                let raw = tap.snapshot();
                boundary::cut(&raw, floor, rate, size, anchor)
            }),
        )
        .await
        .expect("INCONCLUSIVE no complete video end");
        let end = Instant::now();
        assert!(end.duration_since(threshold) < Duration::from_secs(2));
        let (range, sent, arrived) = self.receiver.received(tap);
        let ack = Instant::now();
        assert!(arrived >= begin && arrived <= ack);
        assert!(sent.len() <= 4_000_000);
        let verified = boundary::cut(&sent, floor, rate, size, anchor).unwrap();
        assert_eq!(cut, verified);
        assert!(
            boundary::cut(&sent[..cut.bytes.end], floor, rate, size, anchor).is_none(),
            "accepted without successor"
        );
        assert!(cut.bytes.end + 188 <= sent.len());
        eprintln!("boundary {name} raw={} floor={floor} leading_payload={} decode={}..{} idr={} pictures={} expected={} epoch90={} lookahead={}",
            sent.len(), cut.leading, cut.bytes.start, cut.bytes.end, cut.first_idr, cut.pictures,
            cut.pts.len(), cut.epoch, sent.len() - cut.bytes.end);
        let ns = |instant: Instant| instant.duration_since(self.epoch).as_nanos();
        eprintln!(
            "witness {name} {} {} {} {} {} {} {} {}",
            graph.generation,
            ns(threshold),
            ns(end),
            ns(arrived),
            ns(ack),
            range.start + cut.bytes.start,
            range.start + cut.bytes.end,
            range.start + cut.first_idr
        );
        drop(input);
        drop(sources);
        assert_eq!(self.graph(), graph);
        let trace = feed.trace.lock();

        for (i, source) in trace.sources.iter().enumerate() {
            let active: Vec<_> = source
                .iter()
                .filter(|s| s.time >= begin && s.time < end)
                .collect();
            assert!(
                active.len() >= 30,
                "INCONCLUSIVE insufficient simultaneous source observations"
            );
            for s in source {
                let (camera, n) = s.tag.expect("unidentified source bytes");
                assert!(n < camera_pictures::LIMIT && s.pts.is_some());
                assert_eq!(camera, i);
            }
            for pair in active.windows(2) {
                assert_eq!(pair[0].tag.unwrap().1 + 1, pair[1].tag.unwrap().1);
                let dt = pair[1]
                    .pts
                    .unwrap()
                    .checked_sub(pair[0].pts.unwrap())
                    .unwrap();
                assert!(
                    dt > 0 && (i != self.at || dt.abs_diff(33_333_333) <= 2),
                    "{i}: {dt}"
                );
            }
        }
        let mut rows = Vec::new();
        let source = &trace.sources[self.at];
        for f in &trace.input[first..] {
            let (camera, n) = f.tag.expect("bad encoder tag");
            assert_eq!(camera, self.at);
            assert!(n >= fence);
            let mut found = source.iter().filter(|s| s.tag == f.tag);
            let original = found.next().expect("no source for encoder tag");
            assert!(found.next().is_none(), "duplicate source tag");
            let age = f.time.checked_duration_since(original.time).unwrap();
            assert!(age < Duration::from_secs(1), "stale tag {n} {age:?}");
            let pts = f.pts.unwrap();

            rows.push((n, pts, original.time));
        }
        assert!(rows
            .windows(2)
            .all(|pair| pair[0].0 < pair[1].0 && pair[0].1 < pair[1].1));
        Window {
            generation: graph.generation,
            range,
            rows,
            arrived,
            cut,
        }
    }
}
