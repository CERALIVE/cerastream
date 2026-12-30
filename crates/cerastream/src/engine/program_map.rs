//! The local mpegtsmux can emit tables before all its sink caps arrive.
//! Complete each such PMT in its own stuffing, never wait for a clock or PES.
use super::{program_picture::pad_pid, Session};
use gstreamer::{self as gst, prelude::*};

pub(super) fn install(session: &Session) {
    let Some(sink) = session.program_sink.static_pad("sink") else {
        return;
    };
    let video = session.picture.graph.state.lock().pictures.video();
    sink.add_probe(
        gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
        move |pad, info| {
            let check = |buffer: &mut gst::BufferRef| {
                let Ok(mut bytes) = buffer.map_writable() else {
                    return false;
                };
                bytes.as_chunks_mut::<188>().0.iter_mut().any(|packet| {
                    // One program, PMT PID 0x20, adaptation stuffing, pointer 0.
                    if !packet.starts_with(&[0x47, 0x40, 0x20]) {
                        return false;
                    }
                    pad.peer()
                        .and_then(|p| p.parent_element())
                        .and_then(|mux| streams(&mux, video))
                        .is_some_and(|entries| complete(packet, &entries))
                })
            };
            let native = if let Some(list) = info.buffer_list_mut() {
                let list = list.make_mut();
                (0..list.len()).any(|i| list.get_mut(i).is_some_and(check))
            } else {
                info.buffer_mut().is_some_and(|b| check(b.make_mut()))
            };
            if native {
                gst::PadProbeReturn::Remove
            } else {
                gst::PadProbeReturn::Ok
            }
        },
    );
}

// Read the linked parser, not its negotiated caps. All program audio is stereo.
pub(super) fn streams(mux: &gst::Element, (video, codec): (u16, u8)) -> Option<Vec<u8>> {
    let mut entries = Vec::new();
    for pad in mux.sink_pads() {
        let pid = pad_pid(&pad)?;
        let kind = if pid == video {
            codec
        } else {
            match pad.peer()?.parent_element()?.factory()?.name().as_str() {
                "aacparse" => 0x0f,
                "opusparse" => 0x06,
                _ => return None,
            }
        };
        let descriptors: &[u8] = match kind {
            0x1b => b"\x05\x08HDMV\xff\x1b\x44\x3f",
            0x06 => b"\x05\x04Opus\x7f\x02\x80\x02",
            _ => &[],
        };
        let [hi, lo] = (0xe000 | pid).to_be_bytes();
        entries.extend([kind, hi, lo, 0xf0, u8::try_from(descriptors.len()).ok()?]);
        entries.extend(descriptors);
    }
    Some(entries)
}

/// Both tables as the mux first writes them, with the whole map and the picture's clock.
/// Whoever sends them numbers them.
pub(super) fn tables(video: u16, entries: &[u8]) -> [[u8; 188]; 2] {
    let [hi, lo] = (0xe000 | video).to_be_bytes();
    let pat: [u8; 12] = [0, 0xb0, 13, 0, 1, 0xc1, 0, 0, 0, 1, 0xe0, 32];
    let len = entries.len() as u8 + 13;
    let head: [u8; 12] = [2, 0xb0, len, 0, 1, 0xc1, 0, 0, hi, lo, 0xf0, 0];
    let pmt = [&head[..], entries].concat();
    [(0, &pat[..]), (32, &pmt[..])].map(|(pid, section)| {
        let at = 184 - section.len();
        let mut ts = [0xff; 188];
        ts[..6].copy_from_slice(&[0x47, 0x40, pid, 0x30, (at - 6) as u8, 0]);
        ts[at - 1] = 0;
        ts[at..184].copy_from_slice(section);
        ts[184..].copy_from_slice(&crc(section));
        ts
    })
}

fn crc(section: &[u8]) -> [u8; 4] {
    let mut crc = u32::MAX;
    for &byte in section {
        crc ^= u32::from(byte) << 24;
        for _ in 0..8 {
            crc = (crc << 1) ^ if crc >> 31 == 1 { 0x04c1_1db7 } else { 0 };
        }
    }
    crc.to_be_bytes()
}

// True only once the mux itself supplies the whole map. Preserve the TS
// header, continuity, section version and PCR PID.
fn complete(ts: &mut [u8; 188], entries: &[u8]) -> bool {
    let start = 6 + usize::from(ts[4]);
    if ts[3] & 0x30 != 0x30
        || ts[5] != 0
        || start > 172
        || ts[start - 1] != 0
        || ts[start] != 2
        || ts[start + 10..start + 12] != [0xf0, 0]
    {
        return false;
    }
    // The mux can add a late pad last. Leave native order and descriptors
    // alone once every stream type and PID is present.
    fn tracks(mut data: &[u8]) -> impl Iterator<Item = [u8; 3]> + '_ {
        std::iter::from_fn(move || {
            let header = data.get(..5)?;
            data = data.get(5 + usize::from(header[4])..)?;
            Some([header[0], header[1], header[2]])
        })
    }
    if tracks(entries).all(|track| tracks(&ts[start + 12..184]).any(|t| t == track)) {
        return true;
    }
    // At most one video and four audio entries, each at most 15 bytes.
    if entries.len() < 172 - start || entries.len() > 75 {
        return false;
    }
    let at = 172 - entries.len();
    ts.copy_within(start - 1..start + 12, at - 1);
    ts[4] = (at - 6) as u8;
    ts[at + 2] = (185 - at) as u8;
    ts[at + 12..184].copy_from_slice(entries);
    let check = crc(&ts[at..184]);
    ts[184..].copy_from_slice(&check);
    false
}

#[cfg(test)]
#[test]
fn hevc_with_four_stereo_opus_pads_keeps_the_native_clock_and_map() {
    gst::init().unwrap();
    let mux = gst::ElementFactory::make("mpegtsmux").build().unwrap();
    let pipeline = gst::Pipeline::new();
    pipeline.add(&mux).unwrap();
    mux.request_pad_simple("sink_301").unwrap();
    for id in 401..405 {
        let parser = gst::ElementFactory::make("opusparse").build().unwrap();
        pipeline.add(&parser).unwrap();
        parser
            .static_pad("src")
            .unwrap()
            .link(&mux.request_pad_simple(&format!("sink_{id}")).unwrap())
            .unwrap();
    }
    let entries = streams(&mux, (301, 0x24)).unwrap();
    let mut ts = [0xff; 188];
    ts[..6].copy_from_slice(&[0x47, 0x40, 32, 0x37, 161, 0]);
    ts[166..184].copy_from_slice(&[
        0, 2, 0xb0, 18, 0, 1, 0xc1, 0, 0, 0xe1, 45, 0xf0, 0, 0x24, 0xe1, 45, 0xf0, 0,
    ]);
    assert!(!complete(&mut ts, &entries));
    assert_eq!(&ts[115..124], &[0xe1, 45, 0xf0, 0, 0x24, 0xe1, 45, 0xf0, 0]);
    for (i, track) in ts[124..184].as_chunks::<15>().0.iter().enumerate() {
        assert_eq!(&track[..5], &[6, 0xe1, 145 + i as u8, 0xf0, 10]);
        assert_eq!(&track[5..], b"\x05\x04Opus\x7f\x02\x80\x02");
    }
    let before = ts;
    assert!(complete(&mut ts, &entries));
    assert_eq!(ts, before);
}
