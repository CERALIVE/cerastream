//! Standard post-capture source: the sample-counter behavior of slave-method=none.

use gstreamer as gst;
use gstreamer_app as gst_app;
use parking_lot::Mutex;

pub const RATE: u32 = 8_000;
pub const WRAP: u32 = RATE;
const FRAMES: u64 = 800;

pub fn source(ppm: i32, clock: &gstreamer_check::TestClock) -> gst_app::AppSrc {
    let source = gst_app::AppSrc::builder()
        .is_live(true)
        .format(gst::Format::Time)
        .caps(
            &format!("audio/x-raw,format=F32LE,layout=interleaved,rate={RATE},channels=2")
                .parse::<gst::Caps>()
                .unwrap(),
        )
        .max_buffers(1)
        .build();
    let clock = clock.clone();
    let frames = Mutex::new(0u64);
    source.set_callbacks(
        gst_app::AppSrcCallbacks::builder()
            .need_data(move |source, _| {
                let mut frames = frames.lock();
                let offset = *frames;
                let mut buffer =
                    gst::Buffer::with_size(usize::try_from(FRAMES * 8).unwrap()).unwrap();
                {
                    let mut map = buffer.get_mut().unwrap().map_writable().unwrap();
                    for bytes in map.as_mut_slice().as_chunks_mut::<8>().0 {
                        let phase = std::f64::consts::TAU
                            * u32::try_from(*frames % u64::from(WRAP)).unwrap() as f64
                            / f64::from(WRAP);
                        let (sine, cosine) = phase.sin_cos();
                        bytes[..4].copy_from_slice(&(cosine as f32).to_le_bytes());
                        bytes[4..].copy_from_slice(&(sine as f32).to_le_bytes());
                        *frames += 1;
                    }
                }
                let frequency = u64::try_from(1_000_000 + ppm).unwrap();
                let now = *frames * 1_000_000_000 / u64::from(RATE) * 1_000_000 / frequency;
                let end = *frames;
                drop(frames);
                let data = buffer.get_mut().unwrap();
                data.set_pts(gst::ClockTime::from_nseconds(
                    offset * 1_000_000_000 / u64::from(RATE),
                ));
                data.set_duration(gst::ClockTime::from_nseconds(
                    FRAMES * 1_000_000_000 / u64::from(RATE),
                ));
                data.set_offset(offset);
                data.set_offset_end(end);
                clock.set_time(gst::ClockTime::from_nseconds(now));
                match source.push_buffer(buffer) {
                    Ok(_) | Err(gst::FlowError::Flushing) => {}
                    Err(error) => gst::element_error!(
                        source,
                        gst::StreamError::Failed,
                        ("skew fixture push failed: {error}")
                    ),
                }
            })
            .build(),
    );
    source
}
