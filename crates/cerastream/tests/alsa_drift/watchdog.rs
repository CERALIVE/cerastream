use gst::prelude::*;
use gstreamer as gst;
use gstreamer_check::TestClock;

fn wait_for_capture_end(
    bus: &gst::Bus,
    clock: &TestClock,
    progress_window: gst::ClockTime,
) -> Option<gst::Message> {
    let mut last_progress = clock.time();
    loop {
        // A final clock advance can buy one more interval before a stall is detected.
        if let Some(message) = bus.timed_pop_filtered(
            progress_window,
            &[gst::MessageType::Eos, gst::MessageType::Error],
        ) {
            return Some(message);
        }
        let now = clock.time();
        if now <= last_progress {
            return None;
        }
        last_progress = now;
    }
}

pub(super) fn finish_capture(
    pipeline: &gst::Pipeline,
    clock: &TestClock,
    progress_window: gst::ClockTime,
    ppm: i32,
) -> gst::Message {
    // EOS is still required so the resamplers can drain before shutdown.
    let Some(message) = wait_for_capture_end(&pipeline.bus().unwrap(), clock, progress_window)
    else {
        // NULL and native destructors can wait for the stuck streaming thread.
        eprintln!("accelerated capture stopped making progress: ppm={ppm}");
        std::process::exit(1);
    };
    pipeline.set_state(gst::State::Null).unwrap();
    message
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use std::time::Duration;

    use rustix::event::{poll, PollFd, PollFlags, Timespec};
    use rustix::process::{pidfd_open, Pid, PidfdFlags};

    use super::*;

    const BLOCKED_CHILD: &str = "CERASTREAM_ALSA_WATCHDOG_BLOCKED_CHILD";
    const CALLBACK_ENTERED: &str = "appsink callback entered; blocking the streaming thread";

    #[test]
    fn capture_watchdog_rejects_a_stalled_synthetic_clock() {
        gst::init().unwrap();
        let clock = TestClock::with_start_time(gst::ClockTime::ZERO);
        let bus = gst::Bus::new();

        assert!(wait_for_capture_end(&bus, &clock, gst::ClockTime::ZERO).is_none());
    }

    #[test]
    fn blocked_streaming_callback_fails_without_teardown() {
        if std::env::var_os(BLOCKED_CHILD).is_some() {
            block_streaming_thread();
            return;
        }

        // The child owns the hung native graph; the parent can always kill and reap it.
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "watchdog::tests::blocked_streaming_callback_fails_without_teardown",
                "--nocapture",
            ])
            .env(BLOCKED_CHILD, "1")
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let exited = pidfd_open(Pid::from_child(&child), PidfdFlags::empty()).and_then(|fd| {
            let mut fds = [PollFd::new(&fd, PollFlags::IN)];
            poll(
                &mut fds,
                Some(&Timespec::try_from(Duration::from_secs(10)).unwrap()),
            )
            .map(|ready| ready > 0)
        });
        if exited != Ok(true) {
            child.kill().unwrap();
        }
        let status = child.wait().unwrap();
        let mut stderr = String::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        assert!(stderr.contains(CALLBACK_ENTERED), "{stderr}");
        assert_eq!(
            exited,
            Ok(true),
            "child did not fail before teardown: {stderr}"
        );
        assert_eq!(status.code(), Some(1), "{stderr}");
        assert!(
            stderr.contains("accelerated capture stopped making progress: ppm=100"),
            "{stderr}"
        );
    }

    fn block_streaming_thread() {
        gst::init().unwrap();
        let pipeline = gst::Pipeline::new();
        let clock = TestClock::with_start_time(gst::ClockTime::ZERO);
        pipeline.use_clock(Some(&clock));
        let source = gst::ElementFactory::make("fakesrc")
            .property("num-buffers", 1i32)
            .build()
            .unwrap();
        let sink = gstreamer_app::AppSink::builder()
            .sync(false)
            .async_(false)
            .build();
        let (entered, blocked) = mpsc::sync_channel(0);
        sink.set_callbacks(
            gstreamer_app::AppSinkCallbacks::builder()
                .new_sample(move |_| {
                    entered.send(()).unwrap();
                    loop {
                        std::thread::park();
                    }
                })
                .build(),
        );
        pipeline.add_many([&source, sink.upcast_ref()]).unwrap();
        source.link(&sink).unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        blocked.recv_timeout(Duration::from_secs(5)).unwrap();
        eprintln!("{CALLBACK_ENTERED}");
        let _ = finish_capture(&pipeline, &clock, gst::ClockTime::ZERO, 100);
    }
}
