use std::fs;
use std::io;
use std::sync::mpsc;

use cerastream_ipc::events::{AuthorityView, Event, StopCause, StopOutcome, StreamEnd};
use cerastream_ipc::messages::PreviousStream;

use super::*;
use crate::stream_history::{replace_record, Writer};

const BUDGET: Duration = Duration::from_secs(5);

#[test]
fn e4_empty_history_stays_absent_and_overflow_reports_off_the_publisher_in_fifo_order() {
    const CAPACITY: usize = 2;
    const OVERFLOW: u64 = 3;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("last-stream.json");
    let bus = EventBus::new();
    bus.initialize_lifecycle();
    let (publisher, writer, reports) =
        Writer::spawn(path.clone(), CAPACITY, replace_record).unwrap();
    bus.set_stream_history(publisher);
    assert!(writer.drain(&bus, BUDGET));
    assert!(reports.try_recv().is_err());
    assert!(!path.exists());

    let (entered, writing) = mpsc::channel();
    let (release, held) = mpsc::channel();
    let (saved, writes) = mpsc::channel();
    let mut first = Some((entered, held));
    let (publisher, writer, reports) =
        Writer::spawn(path.clone(), CAPACITY, move |path, record| {
            if let Some((entered, held)) = first.take() {
                entered.send(()).unwrap();
                held.recv_timeout(BUDGET).unwrap();
            }
            replace_record(path, record)?;
            saved.send(record.end.as_ref().unwrap().live_ms).unwrap();
            Ok(())
        })
        .unwrap();
    bus.set_stream_history(publisher);
    let mut published = bus.subscribe();
    let mut publish = |live_ms| {
        let view = AuthorityView {
            last_end: Some(StreamEnd {
                stream_id: format!("12345678-1234-4234-8234-{live_ms:012x}")
                    .try_into()
                    .unwrap(),
                cause: StopCause::Engine,
                outcome: StopOutcome::Quarantined,
                live_ms,
            }),
            ..AuthorityView::default()
        };
        bus.publish_lifecycle(
            Event::status(StreamState::Idle, false, None).with_authority(&view),
            None,
        );
        match &published.try_recv().unwrap().params {
            Event::Status {
                last_end: Some(end),
                ..
            } => assert_eq!(end.live_ms, live_ms),
            event => panic!("missing published end: {event:?}"),
        }
    };
    publish(0);
    writing.recv_timeout(BUDGET).unwrap();
    std::thread::scope(|scope| {
        let _stderr = io::stderr().lock();
        let (published, frames) = mpsc::channel();
        scope.spawn(move || {
            for i in 1..=CAPACITY as u64 + OVERFLOW {
                publish(i);
            }
            publish(CAPACITY as u64 + OVERFLOW + 1);
            published.send(()).unwrap();
        });
        frames
            .recv_timeout(BUDGET)
            .expect("overflow must publish under stderr backpressure");
        release.send(()).unwrap();
        assert!(writer.drain(&bus, BUDGET), "writer must also ignore stderr");
    });
    assert_eq!(
        writes.try_iter().collect::<Vec<_>>(),
        (0..=CAPACITY as u64).collect::<Vec<_>>()
    );
    let counts = reports.recv_timeout(BUDGET).unwrap();
    assert_eq!(counts.dropped, OVERFLOW + 1);
    assert_eq!(counts.write_errors, 0);
    assert!(reports.try_recv().is_err());
    let record: PreviousStream = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(record.end.unwrap().outcome, StopOutcome::Quarantined);
}
