use super::*;
use crate::engine::catchup::CatchUpRing;
use crate::engine::mux_continuity::Accepted;
use crate::engine::{pipeline::attach_appsink, play_state};
use cerastream_core::graph::VideoCodec;
use std::collections::BTreeMap;
use std::sync::{atomic::AtomicU64, mpsc, Arc};
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(5);
/// One AAC frame at 48 kHz.
const FRAME: u64 = 1920;
/// H.264 on 65 and AAC on 66, as the mux describes them.
const MAP: &[u8] = b"\x1b\xe0\x41\xf0\x0a\x05\x08HDMV\xff\x1b\x44\x3f\x0f\xe0\x42\xf0\x00";

fn numbered(mut packet: Packet, counter: u8) -> Packet {
    packet[3] = (packet[3] & 0xf0) | counter;
    packet
}

fn tables(counter: u8) -> [Packet; 2] {
    program_map::tables(65, MAP).map(|table| numbered(table, counter))
}

fn clock_at(time: u64) -> u64 {
    time.wrapping_sub(LEAD) % WRAP
}

/// The start of a sound or a picture at `time`. A picture carries the mux's own clock.
fn unit(id: u8, counter: u8, time: u64) -> Packet {
    let time = time % WRAP;
    let mut packet = [0x55; TS];
    let mut start = 6;
    packet[..6].copy_from_slice(&[0x47, 0x40, id, 0x30 | counter, 1, 0]);
    if id == 65 {
        start = 12;
        packet[4..12].copy_from_slice(&clock_packet(65, clock_at(time))[4..12]);
        packet[4] = 7;
    }
    packet[start..start + 9].copy_from_slice(&[0, 0, 1, 0xc0, 0, 0, 0x80, 0x80, 5]);
    packet[start + 9..start + 14].copy_from_slice(&[
        0x21 | ((time >> 29) as u8 & 14),
        (time >> 22) as u8,
        (time >> 14) as u8 | 1,
        (time >> 7) as u8,
        (time << 1) as u8 | 1,
    ]);
    packet
}

fn without_clock(mut packet: Packet) -> Packet {
    packet[5] &= !0x10;
    packet[6..12].fill(0xff);
    packet
}

fn map() -> Option<Vec<u8>> {
    Some(MAP.to_vec())
}

fn assert_packets(sent: &[Packet], expected: &[&[Packet]]) {
    let mut expected = expected.concat();
    assert!(sent.len().is_multiple_of(GROUP));
    let filler = expected.len().next_multiple_of(GROUP);
    expected.resize(filler, FILLER);
    let brief = |packets: &[Packet]| -> Vec<[u8; 12]> {
        let head = |p: &Packet| std::array::from_fn(|i| p[i]);
        packets.iter().map(head).collect()
    };
    assert_eq!(brief(sent), brief(&expected));
    assert!(sent == expected, "same heads, other payload");
}

#[test]
fn the_tables_are_the_ones_the_mux_writes() {
    let [pat, pmt] = program_map::tables(65, MAP);
    assert_eq!(
        pat[171..],
        [0, 0, 0xb0, 13, 0, 1, 0xc1, 0, 0, 0, 1, 0xe0, 32, 0xa2, 0xc3, 0x29, 0x41]
    );
    assert_eq!(pat[..6], [0x47, 0x40, 0, 0x30, 166, 0]);
    // As recorded from a stock mux whose picture was ready first.
    assert_eq!(pmt[184..], [0x76, 0xd6, 0x66, 0xe7]);
    let section = [0, 2, 0xb0, 33, 0, 1, 0xc1, 0, 0, 0xe0, 65, 0xf0, 0];
    let start = 184 - MAP.len() - section.len();
    assert_eq!(pmt[start..start + section.len()], section);
    assert_eq!(pmt[start + section.len()..184], *MAP);
    assert_eq!(usize::from(pmt[4]) + 5, start);
}

// The last start crosses the 33-bit wrap of the clock, the one before that of the sound.
#[test]
fn early_sound_brings_its_tables_and_a_steady_clock() {
    for start in [324_000_000, WRAP - 3 * FRAME, 5] {
        let mut program = Program::new(65, Accepted::default().handover());
        let at = |n: u8| start + FRAME * u64::from(n);
        let sound = |n: u8| unit(66, n + 1, at(n));
        let clock = |n: u8| clock_packet(65, clock_at(at(n)));
        let muxed: Vec<_> = (0..7).map(sound).collect();
        assert_packets(
            &program.open(&muxed, &map),
            &[
                &tables(0),
                &[clock(0), sound(0), sound(1)],
                &[clock(2), sound(2), sound(3)],
                &[clock(4), sound(4), sound(5)],
                &tables(1),
                &[clock(6), sound(6)],
            ],
        );
        // This picture is older than the last sound. Its clock would step back.
        let late = unit(65, 1, at(5));
        let [pat, pmt] = tables(1);
        assert_packets(
            &program.open(&[pat, pmt, late, sound(7), sound(8)], &map),
            &[&tables(2), &[without_clock(late), sound(7), sound(8)]],
        );
        assert!(program.opening.is_some());
        let ahead = unit(65, 2, at(7));
        assert_packets(&program.open(&[ahead], &map), &[&[ahead]]);
        assert!(program.opening.is_none());
        // The tables still count the two pairs the mux did not write.
        assert!(!program.done());
        let [pat, pmt] = tables(2);
        assert_packets(&program.open(&[pat, pmt], &map), &[&tables(3)]);
    }
}

#[test]
fn nothing_is_left_to_do_once_one_pair_of_tables_was_enough() {
    let mut program = Program::new(65, Accepted::default().handover());
    let sound = unit(66, 1, FRAME * 100);
    program.open(&[sound], &map);
    let [pat, pmt] = tables(1);
    let picture = unit(65, 1, FRAME * 101);
    let sent = program.open(&[pat, pmt, picture], &map);
    assert_packets(&sent, &[&[pat, pmt, picture]]);
    assert!(program.done());
}

#[test]
fn a_picture_that_comes_first_changes_nothing() {
    let mut program = Program::new(65, Accepted::default().handover());
    let [pat, pmt] = tables(1);
    let muxed = [pat, pmt, unit(65, 1, FRAME * 10), unit(66, 1, FRAME * 9)];
    assert_packets(&program.open(&muxed, &map), &[&muxed]);
    assert!(program.done());
}

#[test]
fn a_track_still_being_linked_leaves_the_sound_alone() {
    let mut program = Program::new(65, Accepted::default().handover());
    let (first, second) = (unit(66, 1, FRAME * 9), unit(66, 2, FRAME * 10));
    assert_packets(&program.open(&[first], &|| None), &[&[first]]);
    let clock = clock_packet(65, clock_at(FRAME * 10));
    assert_packets(
        &program.open(&[second], &map),
        &[&tables(0), &[clock, second]],
    );
}

#[test]
fn a_split_clock_counts_only_once_the_connection_takes_the_last_byte() {
    let mut history = Accepted::default();
    let first = clock_packet(65, 100);
    let next = clock_packet(65, 200);
    history.record(&first, TS);
    history.record(&next, 9);
    assert_eq!(history.handover().clock, Some(100));
    history.record(&next, 9);
    history.record(&next[9..], 2);
    history.record(&next[11..], TS - 11);
    assert_eq!(history.handover().clock, Some(200));
}

#[test]
fn first_advancing_aac_opens_a_replacement_before_the_repeat_interval() {
    for last in [324_500_044, WRAP - 400] {
        let mut history = Accepted::default();
        history.record(&clock_packet(65, last), TS);
        let mut program = Program::new(65, history.handover());
        // After AAC priming compensation the first clock in a retained
        // inset recovery was only 858 ticks ahead of the previous graph.
        let time = last + LEAD + 858;
        let first = unit(66, 1, time);
        let second = unit(66, 2, time + FRAME);
        let clock = clock_packet(65, clock_at(time));
        assert_packets(
            &program.open(&[first, second], &map),
            &[&tables(0), &[clock, first, second]],
        );
    }
}

#[test]
fn a_kept_connection_goes_on_counting_and_its_clock_goes_on_ahead() {
    let end = FRAME * 100;
    let old = [&tables(7)[..], &[unit(65, 10, end), unit(66, 4, end)]].concat();
    let mut history = Accepted::default();
    history.record(old.as_flattened(), old.len() * TS);

    // The new mux counts from one. Its picture can come within the first group.
    let at = |n: u8| end + FRAME * (10 + u64::from(n));
    let sound = |n: u8, counter| unit(66, counter, at(n));
    let [pat, pmt] = tables(1);
    let muxed = [
        sound(0, 1),
        sound(1, 2),
        pat,
        pmt,
        unit(65, 1, at(1)),
        sound(2, 3),
        sound(3, 4),
    ];
    let mut program = Program::new(65, history.handover());
    assert_packets(
        &program.open(&muxed, &map),
        &[
            &tables(8),
            &[numbered(clock_packet(65, clock_at(at(0))), 10)],
            &[sound(0, 5), sound(1, 6)],
            &tables(9),
            &[unit(65, 11, at(1)), sound(2, 7), sound(3, 8)],
        ],
    );
    // Media order stays as it is from there on.
    let [pat, pmt] = tables(2);
    assert_packets(
        &program.open(&[sound(4, 5), pat, pmt], &map),
        &[&[sound(4, 9)], &tables(10)],
    );

    // Sound moved earlier by its offset can be older than the last clock.
    let mut program = Program::new(65, history.handover());
    let early = unit(66, 1, end - FRAME * 10);
    assert_packets(
        &program.open(&[early], &map),
        &[&[unit(66, 5, end - FRAME * 10)]],
    );
    let muxed = [unit(66, 2, end + FRAME * 2)];
    let clock = numbered(clock_packet(65, clock_at(end + FRAME * 2)), 10);
    assert_packets(
        &program.open(&muxed, &map),
        &[&tables(8), &[clock, unit(66, 6, end + FRAME * 2)]],
    );
}

/// The stock mux with the engine's own binding, start and appsink. No encoder and no waiting:
/// a query that comes back says that the mux has written everything before it.
struct Rig {
    pipeline: gst::Pipeline,
    mux: gst::Element,
    /// The picture first, then the sounds.
    sources: Vec<gst::Pad>,
    picture: launch_watch::Picture,
    groups: mpsc::Receiver<Option<Vec<u8>>>,
}

impl Rig {
    fn new(codec: VideoCodec) -> Self {
        gst::init().unwrap();
        let pipeline = launch_watch::pipeline();
        let clock = gst::SystemClock::obtain();
        pipeline.use_clock(Some(&clock));
        pipeline.set_start_time(gst::ClockTime::NONE);
        // Everything is due already, so the mux waits for no track.
        let long_ago = gst::ClockTime::from_seconds(20);
        pipeline.set_base_time(clock.time().checked_sub(long_ago).unwrap());
        let mux = gst::ElementFactory::make("mpegtsmux")
            .name("mux")
            .property("alignment", 7i32)
            .build()
            .unwrap();
        let sink = gst::ElementFactory::make("appsink")
            .property("async", false)
            .build()
            .unwrap();
        pipeline.add_many([&mux, &sink]).unwrap();
        mux.link(&sink).unwrap();
        let video = Self::source(&pipeline, &mux, codec.info().parser_factory);
        let picture = launch_watch::Picture::bind(&pipeline, codec).unwrap();
        let program = picture.graph.state.lock().pictures.video();
        let pad = sink.static_pad("sink").unwrap();
        attach(&pad, program, Accepted::default().handover());
        let (sent, groups) = mpsc::channel();
        pad.add_probe(
            gst::PadProbeType::BUFFER_LIST | gst::PadProbeType::EVENT_DOWNSTREAM,
            move |_, info| {
                if let Some(list) = info.buffer_list() {
                    for buffer in list.iter() {
                        let _ = sent.send(Some(buffer.map_readable().unwrap().to_vec()));
                    }
                } else if info
                    .event()
                    .is_some_and(|event| event.type_() == gst::EventType::Eos)
                {
                    let _ = sent.send(None);
                }
                gst::PadProbeReturn::Ok
            },
        )
        .unwrap();
        attach_appsink(
            &sink,
            Arc::new(CatchUpRing::for_session(2000, 20_000_000)),
            Arc::new(AtomicU64::new(0)),
            Instant::now(),
        )
        .unwrap();
        Self {
            pipeline,
            mux,
            sources: vec![video],
            picture,
            groups,
        }
    }

    fn source(pipeline: &gst::Pipeline, mux: &gst::Element, parser: &str) -> gst::Pad {
        let parser = gst::ElementFactory::make(parser).build().unwrap();
        pipeline.add(&parser).unwrap();
        parser.sync_state_with_parent().unwrap();
        let input = mux.request_pad_simple("sink_%d").unwrap();
        // A live input, so that a silent track holds up no other.
        input
            .add_probe(gst::PadProbeType::QUERY_UPSTREAM, |_, info| {
                if let Some(gst::QueryViewMut::Latency(q)) = info.query_mut().map(|q| q.view_mut())
                {
                    q.set(true, gst::ClockTime::ZERO, None);
                    return gst::PadProbeReturn::Handled;
                }
                gst::PadProbeReturn::Ok
            })
            .unwrap();
        let source = parser.static_pad("src").unwrap();
        source.link(&input).unwrap();
        source
    }

    fn add_sounds(&mut self, parser: &str, tracks: usize) {
        for _ in 0..tracks {
            let source = Self::source(&self.pipeline, &self.mux, parser);
            self.sources.push(source);
        }
    }

    fn play(&self) {
        play_state::request(self.pipeline.upcast_ref(), None, None).unwrap();
    }

    fn open(&self, track: usize, caps: &str) {
        let source = &self.sources[track];
        let caps = caps.parse::<gst::Caps>().unwrap();
        let segment = gst::FormattedSegment::<gst::ClockTime>::new();
        for event in [
            gst::event::StreamStart::new(&format!("track-{track}")),
            gst::event::Caps::new(&caps),
            gst::event::Segment::new(&segment),
        ] {
            assert!(source.push_event(event));
        }
    }

    fn push(&self, track: usize, ms: u64, data: Vec<u8>) {
        let mut buffer = gst::Buffer::from_slice(data);
        buffer.make_mut().set_pts(gst::ClockTime::from_mseconds(ms));
        self.sources[track].push(buffer).unwrap();
        self.sources[track].peer_query(&mut gst::query::Drain::new());
    }

    /// Everything the appsink got, and how many whole pictures the engine saw in it.
    fn finish(self) -> (Vec<Packet>, u64) {
        for source in &self.sources {
            assert!(source.push_event(gst::event::Eos::new()));
        }
        let mut bytes = Vec::new();
        while let Some(group) = self.groups.recv_timeout(LIMIT).expect("the mux ends") {
            assert_eq!(group.len(), GROUP * TS);
            bytes.extend(group);
        }
        let pictures = self.picture.graph.state.lock().pictures.count();
        self.pipeline.set_state(gst::State::Null).unwrap();
        let (packets, rest) = bytes.as_chunks::<TS>();
        assert!(rest.is_empty());
        (packets.to_vec(), pictures)
    }
}

const AAC: (&str, &str, u64) = (
    "aacparse",
    "audio/mpeg,mpegversion=4,framed=true,stream-format=raw,profile=lc,\
     rate=48000,channels=2,codec_data=(buffer)1190",
    21,
);
const OPUS: (&str, &str, u64) = (
    "opusparse",
    "audio/x-opus,rate=48000,channels=2,channel-mapping-family=0,\
     stream-count=1,coupled-count=1",
    20,
);

fn open_picture(rig: &Rig, codec: VideoCodec) {
    let caps = format!(
        "{},parsed=true,stream-format=byte-stream,alignment=au,\
         width=1280,height=720,framerate=30/1",
        codec.info().media_type
    );
    rig.open(0, &caps);
}

fn push_picture(rig: &Rig, codec: VideoCodec, n: u64, from: u64) {
    let slice: &[u8] = match (codec, n) {
        (VideoCodec::H265, 0) => &[0, 0, 0, 1, 0x26, 1, 0x80],
        (VideoCodec::H265, _) => &[0, 0, 0, 1, 2, 1, 0x80],
        (_, 0) => &[0, 0, 0, 1, 0x65, 0x80],
        _ => &[0, 0, 0, 1, 0x41, 0x80],
    };
    let mut data = slice.to_vec();
    data.resize(1500, 0x55);
    rig.push(0, from + n * 100 / 3, data);
}

/// Check the whole program as a receiver gets it. Return the packets before the picture.
fn check(packets: &[Packet]) -> &[Packet] {
    let mut counters = BTreeMap::new();
    let mut last = None;
    for (at, packet) in packets.iter().enumerate() {
        let Some(id) = pid(packet) else { continue };
        let (payload, counter) = ((packet[3] >> 4) & 1, packet[3] & 15);
        if let Some(old) = counters.insert(id, counter) {
            assert_eq!(counter, (old + payload) & 15, "PID {id} at {at}");
        }
        if id == 32 {
            let section = 6 + usize::from(packet[4]);
            assert_eq!(packet[section + 8..section + 10], [0xe0, 65], "map at {at}");
        }
        if let Some(now) = clock(packet) {
            assert_eq!(id, 65, "clock at {at}");
            if let Some(last) = last.replace(now) {
                let step = past(now, last).unwrap_or_else(|| panic!("clock back at {at}"));
                assert!(step <= 9_000, "{step} ticks between clocks at {at}");
            }
        }
        if id > 65 {
            assert!(last.is_some(), "sound at {at} before the clock");
        }
    }
    let picture = packets
        .iter()
        .position(|p| pid(p) == Some(65) && p[3] & 0x10 != 0);
    &packets[..picture.unwrap()]
}

fn starts(packets: &[Packet], id: u16) -> usize {
    let start = |p: &&Packet| pid(p) == Some(id) && p[1] & 0x40 != 0;
    packets.iter().filter(start).count()
}

fn sound_first(codec: VideoCodec, (parser, caps, ms): (&str, &str, u64), tracks: u16, late: bool) {
    let mut rig = Rig::new(codec);
    let sounds = usize::from(tracks);
    if late {
        // Embedded sound asks for its track on the playing program.
        rig.play();
        rig.add_sounds(parser, sounds);
    } else {
        rig.add_sounds(parser, sounds);
        rig.play();
    }
    let hear = |rig: &Rig, frames: std::ops::Range<u64>| {
        for n in frames {
            for track in 1..=sounds {
                rig.push(track, n * ms, vec![0xaa; 300]);
            }
        }
    };
    for track in 1..=sounds {
        rig.open(track, caps);
    }
    hear(&rig, 0..16);
    let video = rig.picture.graph.state.lock().pictures.video();
    let entries = program_map::streams(&rig.mux, video).unwrap();
    // The first picture is 200 ms older than the sound the receiver already has.
    open_picture(&rig, codec);
    for n in 0..12 {
        push_picture(&rig, codec, n, 15 * ms - 200);
    }
    hear(&rig, 16..24);
    let (packets, pictures) = rig.finish();
    assert_eq!(pictures, 12);
    let early = check(&packets);
    for id in 66..66 + tracks {
        assert_eq!(starts(early, id), 16, "PID {id} before the picture");
        assert_eq!(starts(&packets, id), 24, "PID {id}");
    }
    assert_eq!(starts(&packets, 65), 12);
    let head: [_; 3] = std::array::from_fn(|i| pid(&packets[i]).unwrap());
    assert_eq!(head, [0, 32, 65]);
    // Early maps and the mux's own are one and the same version.
    let [_, map] = program_map::tables(65, &entries);
    let section = |p: &Packet| p[6 + usize::from(p[4])..].to_vec();
    let mut maps = packets.iter().filter(|p| pid(p) == Some(32));
    assert!(maps.all(|p| section(p) == section(&map)));
}

fn picture_first(codec: VideoCodec, (parser, caps, ms): (&str, &str, u64), tracks: u16) {
    let mut rig = Rig::new(codec);
    rig.add_sounds(parser, usize::from(tracks));
    rig.play();
    open_picture(&rig, codec);
    for n in 0..4 {
        push_picture(&rig, codec, n, 0);
    }
    for track in 1..=usize::from(tracks) {
        rig.open(track, caps);
        rig.push(track, 5 * ms, vec![0xaa; 300]);
    }
    for n in 4..8 {
        push_picture(&rig, codec, n, 0);
    }
    let (packets, pictures) = rig.finish();
    assert_eq!(pictures, 8);
    let early = check(&packets);
    // Nothing but the mux's own tables goes before its first picture.
    let early: Vec<_> = early.iter().map(|p| pid(p).unwrap()).collect();
    assert_eq!(early, [0, 32]);
    for id in 66..66 + tracks {
        assert_eq!(starts(&packets, id), 1, "PID {id}");
    }
}

#[test]
fn every_program_opens_and_stays_on_the_picture_clock() {
    for codec in [VideoCodec::H264, VideoCodec::H265] {
        picture_first(codec, AAC, 0);
        for sound in [AAC, OPUS] {
            for tracks in [1, 4] {
                sound_first(codec, sound, tracks, false);
                sound_first(codec, sound, tracks, true);
                picture_first(codec, sound, tracks);
            }
        }
    }
}

#[test]
fn a_replayed_launch_names_the_picture_again() {
    let rig = Rig::new(VideoCodec::H265);
    let input = rig.mux.static_pad("sink_65").unwrap();
    let named = || {
        let caps = input.current_caps()?;
        Some(caps.structure(0)?.name().to_string())
    };
    assert_eq!(named(), None);
    rig.play();
    assert_eq!(named().as_deref(), Some("video/x-h265"));
    rig.pipeline.set_state(gst::State::Ready).unwrap();
    assert_eq!(named(), None);
    rig.play();
    assert_eq!(named().as_deref(), Some("video/x-h265"));
    rig.pipeline.set_state(gst::State::Null).unwrap();
}
