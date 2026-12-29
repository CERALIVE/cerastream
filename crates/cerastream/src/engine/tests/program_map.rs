use super::*;

#[derive(Clone, Copy, PartialEq)]
enum Opening {
    LateVideo,
    LateAudio,
    VeryLateAudio,
    DelayedClock,
    VideoOnly,
    MissingAudio,
    LateOpus,
}

// Hold back raw input until the other encoder has actually reached the mux.
// Delaying just the encoded payload would let its caps announce the track.
fn staged(f: &Fixture, order: Opening) -> (Arc<Engine>, Arc<Recorder>, StartParams) {
    staged_at(f, order, 0)
}

fn staged_at(f: &Fixture, order: Opening, age: u64) -> (Arc<Engine>, Arc<Recorder>, StartParams) {
    let (engine, record) = setup_cameras(f, &["rear"], false);
    *record.scene.lock() = Scene::Open;
    let mut request = params(if order == Opening::VideoOnly {
        "none"
    } else {
        "default"
    });
    if order == Opening::DelayedClock {
        request.audio.as_mut().unwrap().delay_ms = Some(2000);
    }
    if order == Opening::LateOpus {
        request.audio.as_mut().unwrap().codec = Some("opus".into());
    }
    if order == Opening::VeryLateAudio {
        request.bitrate.max_bitrate = crate::engine::bitrate_bounds::MAX_BITRATE_CEILING_KBPS;
    }
    let build = request.clone();
    let owner = Arc::downgrade(&engine);
    let recorder = record.clone();
    engine.set_test_session_factory(Arc::new(move || {
        let session = owner.upgrade().unwrap().build_session(&build)?;
        if age != 0 {
            session.egress.timeline.seed_age(&session.pipeline, age);
        }
        let film = recorder.last();
        let tap = film.clone();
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
                        tap.native
                            .lock()
                            .extend_from_slice(&b.map_readable().unwrap());
                    }
                    gst::PadProbeReturn::Ok
                },
            )
            .unwrap();
        // The synthetic selector has no latency answer before its first
        // picture. Model a live upstream so the real aggregator times out.
        for pad in session.pipeline.by_name("mux").unwrap().sink_pads() {
            pad.add_probe(gst::PadProbeType::QUERY_UPSTREAM, |_, info| {
                if let Some(gst::QueryViewMut::Latency(q)) = info.query_mut().map(|q| q.view_mut())
                {
                    q.set(true, gst::ClockTime::ZERO, None);
                    return gst::PadProbeReturn::Handled;
                }
                gst::PadProbeReturn::Ok
            })
            .unwrap();
        }
        let upstream = match order {
            Opening::VideoOnly | Opening::DelayedClock => return Ok(session),
            Opening::LateVideo => session.pipeline.by_name("capleg:rear:0"),
            Opening::LateAudio
            | Opening::VeryLateAudio
            | Opening::MissingAudio
            | Opening::LateOpus => session.pipeline.by_name("a_delay"),
        };
        upstream
            .unwrap()
            .static_pad("src")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                let release = match order {
                    Opening::LateVideo => film.audio.load(Ordering::Acquire) >= 16,
                    Opening::LateAudio | Opening::LateOpus => {
                        film.mux_video.load(Ordering::Acquire) >= 8
                    }
                    Opening::VeryLateAudio => {
                        film.mux_video.load(Ordering::Acquire) >= 90
                            && !film.bytes.lock().is_empty()
                    }
                    Opening::MissingAudio | Opening::VideoOnly | Opening::DelayedClock => false,
                };
                if release {
                    gst::PadProbeReturn::Remove
                } else {
                    gst::PadProbeReturn::Drop
                }
            })
            .unwrap();
        Ok(session)
    }));
    (engine, record, request)
}

fn pid(bytes: &[u8]) -> u16 {
    u16::from_be_bytes([bytes[0], bytes[1]]) & 0x1fff
}

fn first_tables(bytes: &[u8], audio: u16, opus: bool) {
    let section = |packet: &[u8]| {
        let start = if packet[3] & 32 != 0 {
            5 + usize::from(packet[4])
        } else {
            4
        };
        start + 1 + usize::from(packet[start])
    };
    let (packets, tail) = bytes.as_chunks::<188>();
    assert!(tail.is_empty());
    let pat = packets.iter().find(|p| pid(&p[1..]) == 0).unwrap();
    for pmt in packets.iter().filter(|p| pid(&p[1..]) == 32) {
        assert_eq!(pid(&pmt[1..]), pid(&pat[section(pat) + 10..]));
        let pmt = &pmt[section(pmt)..];
        assert_eq!(pmt[0], 2);
        let end = 3 + (usize::from(pmt[1] & 15) << 8) + usize::from(pmt[2]) - 4;
        let mut tracks = Vec::new();
        let mut offset = 12 + usize::from(pmt[11]);
        while offset < end {
            tracks.push((pmt[offset], pid(&pmt[offset + 1..])));
            offset += 5 + usize::from(pmt[offset + 4]);
        }
        let mut expected = vec![(0x1b, 65)];
        expected.extend((0..audio).map(|i| (if opus { 6 } else { 0x0f }, 66 + i)));
        let mut residue = u32::MAX;
        for bit in pmt[..end + 4]
            .iter()
            .flat_map(|b| (0..8).rev().map(move |i| (b >> i) & 1))
        {
            let feedback = (residue >> 31) ^ u32::from(bit);
            residue = (residue << 1) ^ (feedback * 0x04c1_1db7);
        }
        assert_eq!(residue, 0, "PMT CRC");
        tracks.sort_unstable_by_key(|t| t.1);
        assert_eq!(tracks, expected, "first PMT");
        assert!(expected.iter().any(|t| t.1 == pid(&pmt[8..])));
        if opus {
            assert!(pmt[..end]
                .windows(10)
                .any(|w| w == b"\x05\x04Opus\x7f\x02\x80\x02"));
        }
    }
    assert!(packets.iter().any(|p| pid(&p[1..]) == 32));
}

async fn opening(order: Opening) {
    let f = Fixture::new();
    let (engine, record, request) = staged(&f, order);
    timeout(Duration::from_secs(7), engine.start(request))
        .await
        .unwrap()
        .unwrap();
    record.confirm(&engine).await;
    let film = record.last();
    if matches!(
        order,
        Opening::VeryLateAudio | Opening::LateAudio | Opening::LateOpus | Opening::DelayedClock
    ) {
        record
            .until(|| {
                film.bytes
                    .lock()
                    .as_chunks::<188>()
                    .0
                    .iter()
                    .any(|p| pid(&p[1..]) == 66)
            })
            .await;
    }
    let mux = film.pipeline.upgrade().unwrap().by_name("mux").unwrap();
    let steady = mux.property::<u64>("latency");
    engine.stop(None).await.unwrap();
    let bytes = film.bytes.lock();
    let native = film.native.lock();
    assert!(native.len() >= bytes.len());
    for (input, output) in native
        .as_chunks::<188>()
        .0
        .iter()
        .zip(bytes.as_chunks::<188>().0)
    {
        if input != output {
            assert_eq!(pid(&input[1..]), 32);
            assert_eq!(&input[..4], &output[..4]);
            let header = |packet: &[u8]| 6 + usize::from(packet[4]);
            assert!(header(input) > header(output));
            assert_eq!(
                &input[header(input) + 3..header(input) + 12],
                &output[header(output) + 3..header(output) + 12]
            );
        }
    }
    first_tables(
        &bytes,
        u16::from(order != Opening::VideoOnly),
        order == Opening::LateOpus,
    );
    if order == Opening::MissingAudio {
        assert!(bytes
            .as_chunks::<188>()
            .0
            .iter()
            .all(|p| pid(&p[1..]) != 66));
    }
    assert_eq!(decoded_luma(&bytes, "mpegts")[0], 255);
    assert_eq!(steady, 0, "startup allowance leaked into live playback");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audio_before_video_caps_still_announces_the_first_picture() {
    opening(Opening::LateVideo).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn video_before_audio_keeps_the_first_picture_and_declares_audio() {
    opening(Opening::LateAudio).await;
    opening(Opening::LateOpus).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn maximum_audio_offset_keeps_the_opening_video() {
    opening(Opening::DelayedClock).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn maximum_encoder_ceiling_with_audio_after_ninety_pictures() {
    opening(Opening::VeryLateAudio).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_audio_uses_the_video_clock() {
    opening(Opening::VideoOnly).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_requested_audio_does_not_hold_video() {
    opening(Opening::MissingAudio).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_audio_never_waits_for_thirty_seconds_of_program_age() {
    for age in [0, 30] {
        let fixture = Fixture::new();
        let (engine, record, request) = staged_at(&fixture, Opening::MissingAudio, age);
        let result = timeout(Duration::from_secs(7), engine.start(request)).await;
        let film = record.last();
        let video = film.mux_video.load(Ordering::Acquire);
        let audio = film.audio.load(Ordering::Acquire);
        assert!(video > 0, "age={age}: no video reached the mux");
        assert_eq!(audio, 0, "age={age}: audio was not withheld");
        result
            .expect("bounded launch")
            .unwrap_or_else(|error| panic!("age={age}s, video={video}, audio={audio}: {error}"));
        record.confirm(&engine).await;
        assert!(!film.bytes.lock().is_empty(), "age={age}: no worker output");
        engine.stop(None).await.unwrap();
        first_tables(&film.bytes.lock(), 1, false);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wrong_opening_video_pid_is_corrected_before_the_first_send() {
    let f = Fixture::new();
    let (engine, record) = setup_cameras(&f, &["rear"], false);
    *record.scene.lock() = Scene::Open;
    let changed = Arc::new(AtomicBool::new(false));
    let inject = changed.clone();
    let owner = Arc::downgrade(&engine);
    engine.set_test_session_factory(Arc::new(move || {
        let session = owner.upgrade().unwrap().build_session(&params("none"))?;
        let inject = inject.clone();
        session
            .program_sink
            .static_pad("sink")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER_LIST, move |_, info| {
                // Change only the H.264 entry in the first PMT. The next
                // native table is intact and the picture PID never changes.
                if let Some(mut first) = info
                    .buffer_list_mut()
                    .and_then(|list| list.make_mut().get_mut(0))
                    .and_then(|buf| buf.map_writable().ok())
                {
                    if let Some(pmt) = first.get_mut(188..376) {
                        if let Some(pos) = pmt.windows(3).position(|w| w == [0x1b, 0xe0, 65]) {
                            pmt[pos + 2] = 90;
                            inject.store(true, Ordering::Release);
                        }
                    }
                }
                gst::PadProbeReturn::Remove
            })
            .unwrap();
        Ok(session)
    }));
    engine.start(params("none")).await.unwrap();
    record.confirm(&engine).await;
    engine.stop(None).await.unwrap();
    assert!(changed.load(Ordering::Acquire));
    first_tables(&record.last().bytes.lock(), 0, false);
}

async fn next_tables(record: &Recorder, film: &Film, from: usize) {
    let position = |bytes: &[u8]| {
        bytes[from..]
            .as_chunks::<188>()
            .0
            .windows(2)
            .position(|pair| pid(&pair[0][1..]) == 0 && pid(&pair[1][1..]) == 32)
    };
    record
        .until(|| position(&film.bytes.lock()).is_some())
        .await;
    let bytes = film.bytes.lock();
    let start = position(&bytes).unwrap();
    first_tables(&bytes[from + start * 188..], 2, false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn both_tracks_stay_mapped_on_black_reconnect_and_camera_return() {
    use crate::engine::capture_rebind::bus_error::CaptureErrorRouter;
    let f = Fixture::new();
    let (engine, record) = setup_cameras(&f, &["rear"], false);
    *record.scene.lock() = Scene::Open;
    let mut request = params("default");
    request.audio = Some(
        serde_json::from_value(json!({
            "inputs":[{"input_id":"silent-source","silent":true,"tracks":[1,2]}]
        }))
        .unwrap(),
    );
    engine.start(request).await.unwrap();
    record.confirm(&engine).await;
    let film = record.last();
    first_tables(&film.bytes.lock(), 2, false);
    let rear = film.source.lock().as_ref().unwrap().upgrade().unwrap();
    CaptureErrorRouter::live(engine.inner.clone()).route(Some(rear.upcast_ref()), "rear lost");
    record
        .until(|| film.program.lock().last() == Some(&16))
        .await;
    let black = film.bytes.lock().len();
    next_tables(&record, &film, black).await;
    record.disconnected.store(true, Ordering::Release);
    record
        .until(|| record.resumed.load(Ordering::Acquire) != 0)
        .await;
    next_tables(&record, &film, record.resumed.load(Ordering::Acquire)).await;
    engine.settled_rebind_tick();
    record
        .until(|| film.program.lock().last() == Some(&235))
        .await;
    let back = film.bytes.lock().len();
    next_tables(&record, &film, back).await;
    engine.stop(None).await.unwrap();
}
