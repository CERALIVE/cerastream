use super::*;
use crate::engine::tests::attempt_start::program_picture::first_map::received_aac;

static FIRST: std::sync::OnceLock<u16> = std::sync::OnceLock::new();
pub(in crate::engine) fn lead(pid: u16) {
    FIRST.set(pid).unwrap();
}
fn pid(p: &[u8]) -> u16 {
    u16::from_be_bytes([p[1] & 31, p[2]])
}
fn pes(p: &[u8]) -> bool {
    p[1] & 64 != 0 && p[3] & 16 != 0
}

// Withhold the late input before encoding, not just its PES. The mux must
// actually emit the leader before the second input can produce a buffer.
pub(super) fn stage(session: &Session) {
    let Some(&first) = FIRST.get() else { return };
    for pad in session.pipeline.by_name("mux").unwrap().sink_pads() {
        pad.add_probe(gst::PadProbeType::QUERY_UPSTREAM, |_, info| {
            if let Some(gst::QueryViewMut::Latency(q)) = info.query_mut().map(|q| q.view_mut()) {
                q.set(true, gst::ClockTime::ZERO, None);
                return gst::PadProbeReturn::Handled;
            }
            gst::PadProbeReturn::Ok
        })
        .unwrap();
    }
    let emitted = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&emitted);
    session
        .program_sink
        .static_pad("sink")
        .unwrap()
        .add_probe(
            gst::PadProbeType::BUFFER_LIST | gst::PadProbeType::BUFFER,
            move |_, info| {
                for b in info
                    .buffer()
                    .map(|b| &**b)
                    .into_iter()
                    .chain(info.buffer_list().into_iter().flat_map(|l| l.iter()))
                {
                    let data = b.map_readable().unwrap();
                    let n = data
                        .as_chunks::<188>()
                        .0
                        .iter()
                        .filter(|p| pid(*p) == first && pes(*p))
                        .count();
                    seen.fetch_add(n, Ordering::Release);
                }
                gst::PadProbeReturn::Ok
            },
        )
        .unwrap();
    let (source, minimum) = if first == 66 {
        (
            session.legs.iter().find(|l| l.is_capture).unwrap().elements[0].clone(),
            16,
        )
    } else {
        (session.pipeline.by_name("a_delay").unwrap(), 8)
    };
    source
        .static_pad("src")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            if emitted.load(Ordering::Acquire) >= minimum {
                gst::PadProbeReturn::Remove
            } else {
                gst::PadProbeReturn::Drop
            }
        })
        .unwrap();
}

pub(super) fn maps(bytes: &[u8]) {
    received_aac(bytes);
    let mut pat = false;
    let mut mapped = false;
    let mut clock = false;
    for (i, p) in bytes.as_chunks::<188>().0.iter().enumerate() {
        let id = pid(p);
        if id == 0 {
            pat = true;
        }
        if id == 32 {
            assert!(pat);
            let at = if p[3] & 32 != 0 {
                5 + usize::from(p[4])
            } else {
                4
            };
            let section = at + 1 + usize::from(p[at]);
            assert_eq!(
                u16::from_be_bytes([p[section + 8] & 31, p[section + 9]]),
                65,
                "map at {i}"
            );
            mapped = true;
        }
        if p[3] & 32 != 0 && p[4] >= 7 && p[5] & 16 != 0 {
            assert!(mapped);
            assert_eq!(id, 65, "clock at {i}");
            clock = true;
        }
        if id == 66 {
            assert!(clock, "AAC before video clock at {i}");
        }
    }
    assert!(clock);
}

pub(in crate::engine) fn ordered(bytes: &[u8], first: u16) {
    maps(bytes);
    let mut units = bytes
        .as_chunks::<188>()
        .0
        .iter()
        .map(|packet| &packet[..])
        .filter(|p| pes(p) && matches!(pid(p), 65 | 66))
        .map(pid);
    let count = units.by_ref().take_while(|&id| id == first).count();
    assert!(
        count >= if first == 66 { 16 } else { 8 },
        "only {count} early units of PID {first}"
    );
    assert!(units.any(|id| id != first));
}
