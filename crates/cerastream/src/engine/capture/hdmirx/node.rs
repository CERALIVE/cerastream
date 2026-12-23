use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;

use cerastream_core::sources::dv_timings::{probe_dv_timings, DvProbe};
use cerastream_ipc::error::CaptureCause;

use super::{Colorimetry, CurrentFormat};

// v4l2_format's union includes a pointer; preserve its native alignment without
// reading a Rust union or creating references to packed v4l2_pix_format_mplane.
#[repr(C)]
struct FormatPayload {
    alignment: [usize; 0],
    bytes: [u8; 200],
}

#[repr(C)]
struct Format {
    kind: u32,
    payload: FormatPayload,
}

const fn request(direction: libc::c_ulong, size: usize, number: libc::c_ulong) -> libc::c_ulong {
    (direction << 30) | ((size as libc::c_ulong) << 16) | (0x56 << 8) | number
}

pub(crate) fn probe(path: &str) -> Result<CurrentFormat, CaptureCause> {
    probe_with(probe_dv_timings(path), || {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .map_err(|error| classify_io(&error))?;
        get_format(&file, 9)
            .or_else(|error| match error.raw_os_error() {
                Some(libc::EINVAL | libc::ENOTTY) => get_format(&file, 1),
                _ => Err(error),
            })
            .map_err(|error| classify_io(&error))
    })
}

fn probe_with(
    timings: DvProbe,
    read_format: impl FnOnce() -> Result<Format, CaptureCause>,
) -> Result<CurrentFormat, CaptureCause> {
    let mode = match timings {
        DvProbe::Locked(mode) => mode,
        DvProbe::NoSignal => return Err(CaptureCause::NoSignal),
        DvProbe::Unsupported => return Err(CaptureCause::NegotiationFailed),
    };
    let raw = read_format()?;
    let current = decode_format(raw.kind, &raw.payload.bytes, mode.framerate)?;
    // G_FMT dimensions can still be the boot default: v4l2src owns applying
    // queried timings during negotiation, after this preflight builds its caps.
    Ok(CurrentFormat {
        width: mode.width,
        height: mode.height,
        ..current
    })
}

fn get_format(file: &File, kind: u32) -> std::io::Result<Format> {
    let mut format = Format {
        kind,
        payload: FormatPayload {
            alignment: [],
            bytes: [0; 200],
        },
    };
    // SAFETY: [Category 8 — FFI] the native-aligned, initialized v4l2_format
    // buffer has the ioctl's exact size; file owns the fd and the kernel retains
    // no pointer after this synchronous G_FMT. Only integer bytes are decoded.
    let result = unsafe {
        libc::ioctl(
            file.as_raw_fd(),
            request(3, size_of::<Format>(), 4),
            &mut format,
        )
    };
    if result < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(format)
    }
}

pub(crate) fn decode_format(
    kind: u32,
    bytes: &[u8; 200],
    framerate: String,
) -> Result<CurrentFormat, CaptureCause> {
    let word = |offset| {
        u32::from_ne_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ])
    };
    let colorimetry = match kind {
        9 => Colorimetry {
            colorspace: word(16),
            ycbcr_enc: u32::from(bytes[182]),
            quantization: u32::from(bytes[183]),
            xfer_func: u32::from(bytes[184]),
        },
        1 => Colorimetry {
            colorspace: word(24),
            ycbcr_enc: word(36),
            quantization: word(40),
            xfer_func: word(44),
        },
        _ => return Err(CaptureCause::NegotiationFailed),
    };
    Ok(CurrentFormat {
        width: word(0),
        height: word(4),
        fourcc: word(8).to_le_bytes(),
        field: word(12),
        framerate,
        colorimetry,
    })
}

fn classify_io(error: &std::io::Error) -> CaptureCause {
    match error.raw_os_error() {
        Some(libc::EBUSY) => CaptureCause::DeviceBusy,
        Some(libc::ENOLINK | libc::ENOLCK) => CaptureCause::NoSignal,
        _ => CaptureCause::NegotiationFailed,
    }
}

#[repr(C)]
struct Subscription {
    kind: u32,
    id: u32,
    flags: u32,
    reserved: [u32; 5],
}

#[repr(C)]
struct Event {
    kind: u32,
    payload: [u64; 8],
    pending: u32,
    sequence: u32,
    timestamp: libc::timespec,
    id: u32,
    reserved: [u32; 8],
}

pub(crate) enum SourceChanges {
    Kernel(File),
    #[cfg(test)]
    Mock(std::sync::atomic::AtomicBool),
}

impl SourceChanges {
    pub(crate) fn subscribe(path: &str) -> std::io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)?;
        let mut subscription = Subscription {
            kind: 5,
            id: 0,
            flags: 0,
            reserved: [0; 5],
        };
        // SAFETY: [Category 8 — FFI] exact initialized v4l2_event_subscription
        // layout, exclusive borrow for the call, fd owned by file, no retained pointer.
        let result = unsafe {
            libc::ioctl(
                file.as_raw_fd(),
                request(1, size_of::<Subscription>(), 90),
                &mut subscription,
            )
        };
        if result < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(Self::Kernel(file))
        }
    }

    #[cfg(test)]
    pub(crate) fn take_changed(&self) -> std::io::Result<bool> {
        let (changed, error) = self.poll();
        error.map_or(Ok(changed), Err)
    }

    pub(crate) fn poll(&self) -> (bool, Option<std::io::Error>) {
        let file = match self {
            Self::Kernel(file) => file,
            #[cfg(test)]
            Self::Mock(pending) => {
                return (
                    pending.swap(false, std::sync::atomic::Ordering::SeqCst),
                    None,
                )
            }
        };
        poll_events(|event| dqevent(file, event))
    }
}

fn dqevent(file: &File, event: &mut Event) -> std::io::Result<()> {
    // SAFETY: [Category 8 — FFI] exact initialized native v4l2_event
    // layout and ioctl size; O_NONBLOCK bounds the call, self owns its fd.
    let result =
        unsafe { libc::ioctl(file.as_raw_fd(), request(2, size_of::<Event>(), 89), event) };
    if result < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// The kernel's "nothing queued right now" answer to a NON-BLOCKING `VIDIOC_DQEVENT`.
///
/// `EWOULDBLOCK`/`EAGAIN` is the answer every other non-blocking V4L2 call gives and
/// the only one this drain used to accept. The event queue does not use it:
/// `drivers/media/v4l2-core/v4l2-event.c::__v4l2_event_dequeue()` opens with
/// `if (list_empty(&fh->available)) return -ENOENT;`, and `v4l2_event_dequeue()`'s own
/// blocking wrapper loops `while (ret == -ENOENT)` around it — which is what proves
/// `-ENOENT` is the benign empty-queue answer rather than a fault. Treating it as fatal
/// retired the source-change watch on the FIRST poll of every session (303 retirements
/// over three days of production journals on a released build), so the
/// `V4L2_EVENT_SOURCE_CHANGE` budget reset that wakes HDMI recovery on cable return
/// never fired.
///
/// Scope: this is asked ONLY of an error from the `VIDIOC_DQEVENT` ioctl above, on an
/// fd this type already opened and owns. It is not a general `ENOENT` classifier — a
/// device that genuinely disappears out from under an open fd answers `ENODEV`, and
/// `subscribe`'s own `open`/`VIDIOC_SUBSCRIBE_EVENT` failures never reach here.
fn dqevent_queue_empty(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::WouldBlock || error.raw_os_error() == Some(libc::ENOENT)
}

#[cfg(test)]
fn drain_changed(dequeue: impl FnMut(&mut Event) -> std::io::Result<()>) -> std::io::Result<bool> {
    let (changed, error) = poll_events(dequeue);
    error.map_or(Ok(changed), Err)
}

fn poll_events(
    mut dequeue: impl FnMut(&mut Event) -> std::io::Result<()>,
) -> (bool, Option<std::io::Error>) {
    let mut changed = false;
    for _ in 0..32 {
        let mut event = Event {
            kind: 0,
            payload: [0; 8],
            pending: 0,
            sequence: 0,
            timestamp: libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            id: 0,
            reserved: [0; 8],
        };
        if let Err(error) = dequeue(&mut event) {
            return (changed, (!dqevent_queue_empty(&error)).then_some(error));
        }
        changed |= event.kind == 5;
        if event.pending == 0 {
            break;
        }
    }
    (changed, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cerastream_core::sources::dv_timings::DvMode;

    fn queried_4k() -> DvProbe {
        DvProbe::Locked(DvMode {
            width: 3840,
            height: 2160,
            framerate: "60000/1001".into(),
        })
    }

    fn applied_vga() -> Format {
        let mut bytes = [0; 200];
        for (offset, value) in [
            (0, 640u32),
            (4, 480),
            (8, u32::from_le_bytes(*b"NV16")),
            (12, 1),
            (16, 3),
        ] {
            bytes[offset..offset + 4].copy_from_slice(&value.to_ne_bytes());
        }
        bytes[182] = 2;
        bytes[183] = 2;
        bytes[184] = 1;
        Format {
            kind: 9,
            payload: FormatPayload {
                alignment: [],
                bytes,
            },
        }
    }

    #[test]
    fn queried_mode_drives_capture_caps_when_applied_format_is_stale() {
        // Given a locked 4K59.94 source and the receiver's unapplied VGA format.
        let timings = queried_4k();
        // When the read-only preflight feeds the production capture builder.
        let current = probe_with(timings, || Ok(applied_vga()))
            .expect("stale applied dimensions must not refuse a locked source");
        let graph = super::super::build(
            "/dev/mock-hdmirx",
            "video/x-raw,format=NV12,width=1920,height=1080,framerate=60/1",
            &current,
            || {
                let profile = cerastream_hal::profile(cerastream_hal::HardwareKind::Rk3588);
                crate::engine::converter_preflight::resolve_from_probe(
                    profile.capture_normalization(),
                    true,
                )
            },
        )
        .expect("queried mode can negotiate through RGA");
        // Then the source caps request the queried mode, preserving G_FMT metadata.
        use std::str::FromStr;
        let caps =
            gstreamer::Caps::from_str(graph.elements[1].prop_value("caps").unwrap()).unwrap();
        let input = caps.structure(0).unwrap();
        assert_eq!(input.get::<i32>("width"), Ok(3840));
        assert_eq!(input.get::<i32>("height"), Ok(2160));
        assert_eq!(input.get::<String>("format").unwrap(), "NV16");
        assert_eq!(
            input.get::<gstreamer::Fraction>("framerate"),
            Ok(gstreamer::Fraction::new(60000, 1001))
        );
        assert_eq!(current.field, 1);
        assert_eq!(
            current.colorimetry,
            Colorimetry {
                colorspace: 3,
                ycbcr_enc: 2,
                quantization: 2,
                xfer_func: 1,
            }
        );
        assert_eq!(graph.elements[0].factory, "v4l2src");
        assert_eq!(graph.elements[2].factory, "rgaconvert");
    }

    #[test]
    fn unsupported_timings_still_fail_negotiation_before_reading_format() {
        // Given a receiver that cannot report supported timings.
        let timings = DvProbe::Unsupported;
        // When preflight classifies the query outcome.
        let result = probe_with(timings, || panic!("unsupported timings need no G_FMT"));
        // Then the typed negotiation failure is preserved.
        assert_eq!(result, Err(CaptureCause::NegotiationFailed));
    }

    #[test]
    fn missing_signal_still_fails_before_reading_format() {
        // Given an unlocked receiver.
        let timings = DvProbe::NoSignal;
        // When preflight classifies the query outcome.
        let result = probe_with(timings, || panic!("no signal needs no G_FMT"));
        // Then lack of signal is not collapsed into negotiation failure.
        assert_eq!(result, Err(CaptureCause::NoSignal));
    }

    #[test]
    fn unsupported_format_layout_still_fails_negotiation_with_locked_timings() {
        // Given a locked mode but neither supported G_FMT layout.
        let raw = Format {
            kind: 0,
            ..applied_vga()
        };
        // When the probe decodes the response.
        let result = probe_with(queried_4k(), || Ok(raw));
        // Then decode_format's typed fallback still rejects it.
        assert_eq!(result, Err(CaptureCause::NegotiationFailed));
    }

    #[test]
    fn format_read_errors_keep_their_typed_causes() {
        // Given each relevant kernel failure while a source is locked.
        for (errno, cause) in [
            (libc::EBUSY, CaptureCause::DeviceBusy),
            (libc::ENOLINK, CaptureCause::NoSignal),
            (libc::ENOLCK, CaptureCause::NoSignal),
            (libc::EINVAL, CaptureCause::NegotiationFailed),
            (libc::EIO, CaptureCause::NegotiationFailed),
        ] {
            // When the read failure passes through the production classifier.
            let result = probe_with(queried_4k(), || {
                Err(classify_io(&std::io::Error::from_raw_os_error(errno)))
            });
            // Then the mismatch fix has not bypassed the I/O failure contract.
            assert_eq!(result, Err(cause));
        }
    }

    #[test]
    fn v4l2_native_layout_matches_linux_uapi() {
        assert_eq!(size_of::<Subscription>(), 32);
        assert_eq!(std::mem::offset_of!(Format, payload), align_of::<usize>());
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(size_of::<Format>(), 208);
            assert_eq!(size_of::<Event>(), 136);
            assert_eq!(std::mem::offset_of!(Event, timestamp), 80);
            assert_eq!(request(3, size_of::<Format>(), 4), 0xc0d05604);
        }
    }

    #[test]
    fn single_planar_format_decodes_all_four_color_fields() {
        let mut bytes = [0; 200];
        for (offset, value) in [
            (0, 720u32),
            (4, 576),
            (8, u32::from_le_bytes(*b"BGR3")),
            (12, 1),
            (24, 6),
            (36, 1),
            (40, 1),
            (44, 2),
        ] {
            bytes[offset..offset + 4].copy_from_slice(&value.to_ne_bytes());
        }
        let current = decode_format(1, &bytes, "25/1".into()).unwrap();
        assert_eq!(
            (current.width, current.height, current.fourcc),
            (720, 576, *b"BGR3")
        );
        assert_eq!(
            current.colorimetry,
            Colorimetry {
                colorspace: 6,
                ycbcr_enc: 1,
                quantization: 1,
                xfer_func: 2
            }
        );
    }

    #[test]
    fn source_change_mock_drains_once_like_the_nonblocking_kernel_queue() {
        let watch = SourceChanges::Mock(std::sync::atomic::AtomicBool::new(true));
        assert!(watch.take_changed().unwrap());
        assert!(!watch.take_changed().unwrap());
    }

    fn stub_dqevent(
        answers: Vec<std::io::Result<(u32, u32)>>,
    ) -> (
        impl FnMut(&mut Event) -> std::io::Result<()>,
        std::rc::Rc<std::cell::Cell<usize>>,
    ) {
        let calls = std::rc::Rc::new(std::cell::Cell::new(0));
        let counter = std::rc::Rc::clone(&calls);
        let mut answers = answers.into_iter();
        let dequeue = move |event: &mut Event| {
            counter.set(counter.get() + 1);
            match answers
                .next()
                .unwrap_or_else(|| Err(std::io::Error::from_raw_os_error(libc::ENOENT)))
            {
                Ok((kind, pending)) => {
                    event.kind = kind;
                    event.pending = pending;
                    Ok(())
                }
                Err(error) => Err(error),
            }
        };
        (dequeue, calls)
    }

    #[test]
    fn an_empty_event_queue_answers_enoent_and_the_watch_keeps_polling() {
        // Given the kernel's non-blocking empty-queue answer on the first poll of a session.
        let (dequeue, calls) =
            stub_dqevent(vec![Err(std::io::Error::from_raw_os_error(libc::ENOENT))]);
        // When the production drain classifies it.
        let outcome = drain_changed(dequeue);
        // Then nothing changed, nothing is retired, and the ioctl really was attempted.
        assert!(!outcome.expect("an empty event queue is not a fault"));
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn the_historical_wouldblock_empty_answer_is_still_accepted() {
        // Given a driver that reports the conventional non-blocking empty answer.
        let (dequeue, _) = stub_dqevent(vec![Err(std::io::Error::from_raw_os_error(libc::EAGAIN))]);
        // When the production drain classifies it.
        let outcome = drain_changed(dequeue);
        // Then the pre-existing contract is unchanged.
        assert!(!outcome.expect("EAGAIN remains the benign empty answer"));
    }

    #[test]
    fn a_real_source_change_is_still_dequeued_and_reported() {
        // Given a queued V4L2_EVENT_SOURCE_CHANGE followed by the empty-queue answer.
        let (dequeue, calls) = stub_dqevent(vec![
            Ok((5, 1)),
            Err(std::io::Error::from_raw_os_error(libc::ENOENT)),
        ]);
        // When the production drain reads it.
        let outcome = drain_changed(dequeue);
        // Then the event is reported and the drain continued past it to empty.
        assert!(outcome.expect("a queued event is not a fault"));
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn an_unrelated_event_ahead_of_a_source_change_does_not_hide_it() {
        // Given an unrelated event queued ahead of the source change.
        let (dequeue, _) = stub_dqevent(vec![Ok((3, 1)), Ok((5, 0))]);
        // When the production drain reads the queue.
        let outcome = drain_changed(dequeue);
        // Then the source change is still reported.
        assert!(outcome.expect("draining past an unrelated event is not a fault"));
    }

    #[test]
    fn a_genuinely_fatal_dequeue_failure_still_retires_the_watch() {
        // Given failures that are real faults rather than an empty queue.
        for errno in [libc::ENODEV, libc::EBADF, libc::EINVAL, libc::EIO] {
            let (dequeue, _) = stub_dqevent(vec![Err(std::io::Error::from_raw_os_error(errno))]);
            // When the production drain classifies each one.
            let outcome = drain_changed(dequeue);
            // Then the ENOENT allowance has not swallowed it.
            assert_eq!(
                outcome
                    .expect_err("a real fault must retire the watch")
                    .raw_os_error(),
                Some(errno)
            );
        }
    }

    #[test]
    fn a_fatal_failure_after_a_source_change_still_retires_the_watch() {
        // Given a queued source change followed by a real fault.
        let (dequeue, _) = stub_dqevent(vec![
            Ok((5, 1)),
            Err(std::io::Error::from_raw_os_error(libc::ENODEV)),
        ]);
        // When the production drain reads the queue.
        let outcome = drain_changed(dequeue);
        // Then the fault wins over the already-seen event.
        assert_eq!(
            outcome
                .expect_err("a real fault must retire the watch")
                .raw_os_error(),
            Some(libc::ENODEV)
        );
        let (dequeue, _) = stub_dqevent(vec![
            Ok((5, 1)),
            Err(std::io::Error::from_raw_os_error(libc::ENODEV)),
        ]);
        let (changed, fault) = poll_events(dequeue);
        assert!(changed);
        assert_eq!(fault.unwrap().raw_os_error(), Some(libc::ENODEV));
    }
}
