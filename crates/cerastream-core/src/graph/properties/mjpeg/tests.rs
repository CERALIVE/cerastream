//! Exercise the actual pad admission decision independently of decoder timing.
//! The integration tests cover decoding; these compact marker streams let us
//! exhaust both cut positions, including inside segment lengths and entropy.
use super::{accept, gst};

const SOF: &[u8] = &[0xff, 0xc0, 0, 11, 8, 0, 16, 0, 16, 1, 1, 0x11, 0];
const SCAN: &[u8] = &[
    0xff, 0xda, 0, 8, 1, 1, 0, 0, 63, 0, 42, 0xff, 0, 0xff, 0xd0, 43,
];
const EOI: &[u8] = &[0xff, 0xd9];
const SOI: &[u8] = &[0xff, 0xd8];

fn check(stream: &[u8], good: std::ops::Range<usize>, cuts: &[usize]) {
    let mut pending = Default::default();
    let mut from = 0;
    for to in cuts.iter().copied().chain([stream.len()]) {
        let mut buffer = gst::Buffer::from_mut_slice(stream[from..to].to_vec());
        buffer
            .get_mut()
            .unwrap()
            .set_pts(gst::ClockTime::from_nseconds(u64::try_from(from).unwrap()));
        let admitted = accept(&mut pending, &mut buffer, (16, 16));
        assert_eq!(
            admitted,
            to >= good.end,
            "good={good:?} cuts={cuts:?} at {to}"
        );
        if admitted {
            let start = cuts
                .iter()
                .copied()
                .take_while(|&p| p <= good.start)
                .last()
                .unwrap_or(0);
            assert_eq!(
                buffer.pts(),
                Some(gst::ClockTime::from_nseconds(u64::try_from(start).unwrap())),
                "good={good:?} cuts={cuts:?}"
            );
            assert_eq!(
                buffer.map_readable().unwrap().as_slice(),
                &stream[good.start..to],
                "good={good:?} cuts={cuts:?}"
            );
            return;
        }
        from = to;
    }
    panic!("no accepted picture for {cuts:?}");
}

#[test]
fn first_matching_picture_is_invariant_under_buffer_partitioning() {
    gst::init().unwrap();
    let good = [SOI, SOF, SCAN, EOI].concat();
    let truncated = [SOI, SOF, SCAN].concat();
    let mut stale = good.clone();
    stale[8] = 8;
    let app = [
        &[0xff, 0xe1, 0, u8::try_from(good.len() + 2).unwrap()][..],
        &good,
    ]
    .concat();
    let mut malformed = SOF.to_vec();
    malformed[9] = 4;
    let prefixes = [
        vec![],
        truncated.clone(),
        [truncated.as_slice(), &[0xff]].concat(),
        stale.clone(),
        [stale.as_slice(), &stale, &[0x12, 0xff, 0x00]].concat(),
        [SOI, SOF, SOF, SCAN, EOI].concat(),
        [SOI, &malformed, SCAN, EOI].concat(),
        [SOI, &[0xff, 0xc0, 0, 1], EOI].concat(),
        [SOI, &app, &stale[2..]].concat(),
        [SOI, &stale[2..2 + SOF.len()], &app, SCAN, EOI].concat(),
        [app.as_slice(), &stale[2..]].concat(),
        [SOF, SCAN, &app, EOI].concat(),
        [stale.as_slice(), &truncated].concat(),
    ];
    for prefix in prefixes {
        let range = prefix.len()..prefix.len() + good.len();
        let stream = [prefix.as_slice(), &good, &[0x12, 0x34], &stale].concat();
        check(&stream, range.clone(), &[]);
        for a in 1..stream.len() {
            check(&stream, range.clone(), &[a]);
            for b in a + 1..stream.len() {
                check(&stream, range.clone(), &[a, b]);
            }
        }
        check(&stream, range, &(1..stream.len()).collect::<Vec<_>>());
    }
}
