use super::{capture::resolve::sysfs_root, launch_watch::Watch};
use cerastream_core::sources::{usb_attachment::UsbAttachment, DiscoveredDevice};
use cerastream_ipc::EngineError;
use gst::prelude::*;
use gstreamer as gst;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

#[cfg(test)]
use std::time::{Duration, Instant};

/// A program camera read through its `/dev/videoN` node. The number names whichever
/// camera has it when it is opened, so only the open file tells which one that was.
pub(super) struct NodeCamera {
    /// Weak: the graph owns its source, and its teardown must be able to drop it.
    source: gst::glib::WeakRef<gst::Element>,
    camera: DiscoveredDevice,
    entry: PathBuf,
    registered: Option<u64>,
}

/// The kernel's registration behind a node: another one, even of the same number, is
/// another object.
fn registration(entry: &Path) -> Option<u64> {
    Some(entry.metadata().ok()?.ino())
}

impl NodeCamera {
    /// `None` for a leg that opens no node, and for a raw receiver wired to the board,
    /// whose node no other camera can take.
    pub(super) fn of(camera: &DiscoveredDevice, elements: &[gst::Element]) -> Option<Self> {
        let made_by = |name: &str| {
            let mut elements = elements.iter();
            elements.find(|e| e.factory().is_some_and(|f| f.name() == name))
        };
        let source = made_by("v4l2src")?;
        if camera.usb_attachment.is_none() && made_by("jpegparse").is_none() {
            return None;
        }
        let name = camera.path.as_deref()?.strip_prefix("/dev/")?;
        let entry = sysfs_root().join("sys/class/video4linux").join(name);
        Some(Self {
            source: source.downgrade(),
            camera: camera.clone(),
            registered: registration(&entry),
            entry,
        })
    }

    /// Whether the file its source holds open is the camera the leg was built from.
    fn proved(&self) -> bool {
        let Some(source) = self.source.upgrade() else {
            return false;
        };
        // A source that did not open reports -1, which names no file.
        let file = format!("/proc/self/fd/{}", source.property::<i32>("device-fd"));
        let (Ok(file), Ok(number)) = (
            std::fs::metadata(file),
            std::fs::read_to_string(self.entry.join("dev")),
        ) else {
            return false;
        };
        let device = file.rdev();
        // A file from an earlier registration of the number can deliver nothing.
        number.trim() == format!("{}:{}", libc::major(device), libc::minor(device))
            && UsbAttachment::for_node(&sysfs_root(), &self.camera) == self.camera.usb_attachment
            && (self.camera.usb_attachment.is_some()
                || self.registered.is_some() && registration(&self.entry) == self.registered)
    }
}

/// Open the graph's node cameras before the program plays, each on its own: one that
/// is gone must not fail the state change of the others. [`unproved`] judges them.
pub(super) fn open_nodes(graph: &Watch) {
    let sources: Vec<gst::Element> = {
        let nodes = graph.nodes.lock();
        nodes.iter().filter_map(|n| n.source.upgrade()).collect()
    };
    for source in sources {
        // Its error is this camera's alone. On the graph's bus it would end the Start.
        let bus = source.bus();
        source.set_bus(None);
        if let Err(error) = source.set_state(gst::State::Ready) {
            cerastream_core::jlog!(Warning, "{} did not open: {error}", source.name());
        }
        source.set_bus(bus.as_ref());
    }
}

/// The node cameras whose open file is not the camera their leg was built from.
pub(super) fn unproved(graph: &Watch) -> Vec<String> {
    let nodes = std::mem::take(&mut *graph.nodes.lock());
    let unproved = nodes.into_iter().filter(|node| !node.proved());
    unproved.map(|node| node.camera.id).collect()
}

fn prepare(element: &gst::Element, wanted: gst::State) -> Result<(), EngineError> {
    element
        .set_state(wanted)
        .map_err(|e| EngineError::Internal(format!("set {wanted:?}: {e}")))?;
    match element.state(gst::ClockTime::ZERO) {
        (
            Ok(gst::StateChangeSuccess::Success | gst::StateChangeSuccess::NoPreroll),
            current,
            gst::State::VoidPending,
        ) if current == wanted => Ok(()),
        other => Err(EngineError::Internal(format!(
            "incomplete {wanted:?}: {other:?}"
        ))),
    }
}

pub(super) struct LaunchPads {
    pub(super) video: Option<(gst::Element, gst::Pad)>,
    pub(super) audio: Vec<(gst::Element, gst::Pad)>,
}

pub(super) fn request(
    pipeline: &gst::Element,
    selection: Option<LaunchPads>,
    cancel: Option<&cerastream_transport::ReconnectCancel>,
) -> Result<(), EngineError> {
    let check = || {
        if cancel.is_some_and(|c| c.check().is_err()) {
            Err(EngineError::StartCancelled)
        } else {
            Ok(())
        }
    };
    check()?;
    let play = || {
        if let Some(pads) = &selection {
            prepare(pipeline, gst::State::Ready)?;
            check()?;
            // Only selectors cross their reset before any producer can push.
            // Mix switches live one bin deeper than the single microphone.
            for (switch, pad) in &pads.audio {
                if !switch.has_as_ancestor(pipeline) {
                    return Err(EngineError::Internal("detached sound switch".into()));
                }
                let selection = super::launch_watch::Selection::audio(switch, pad)?;
                prepare(switch, gst::State::Paused)?;
                selection.apply()?;
                check()?;
            }
        }
        if let Some((switch, pad)) = selection.as_ref().and_then(|pads| pads.video.as_ref()) {
            if switch.parent().as_ref() != Some(pipeline.upcast_ref::<gst::Object>()) {
                return Err(EngineError::Internal(
                    "selected switch is not in the program".into(),
                ));
            }
            let selection = super::launch_watch::Selection::begin(switch, pad)?;
            // Only the selector crosses its reset. No producer can run in READY.
            prepare(switch, gst::State::Paused)?;
            selection.apply()?;
            check()?;
        }
        super::program_clock::declare(pipeline)?;
        // Cameras open on the way to PAUSED. When one fails with PLAYING still pending,
        // GStreamer resumes that attempt on a thread of its own, which opens the others
        // once more than the replay below needs.
        for state in [gst::State::Paused, gst::State::Playing] {
            pipeline
                .set_state(state)
                .map_err(|e| EngineError::Internal(format!("set PLAYING: {e}")))?;
        }
        Ok(())
    };
    let played = play();
    let graph = pipeline
        .downcast_ref::<gst::Pipeline>()
        .and_then(super::launch_watch::watch);
    if played.is_err() && graph.is_some_and(|graph| graph.set_aside_lost()) {
        return play();
    }
    played
}

pub(super) fn settled(
    result: gst::StateChangeSuccess,
    current: gst::State,
    pending: gst::State,
) -> bool {
    matches!(
        (result, current, pending),
        (
            gst::StateChangeSuccess::Success | gst::StateChangeSuccess::NoPreroll,
            gst::State::Playing,
            gst::State::VoidPending
        )
    )
}

pub(super) fn timeout_error(
    timeout: gst::ClockTime,
    result: gst::StateChangeSuccess,
    current: gst::State,
    pending: gst::State,
) -> EngineError {
    EngineError::Internal(format!(
        "pipeline did not reach PLAYING within {timeout}: result={result:?}, current={current:?}, pending={pending:?}"
    ))
}

#[cfg(test)]
pub(super) fn start(
    pipeline: &gst::Pipeline,
    timeout: gst::ClockTime,
    cancel: Option<&cerastream_transport::ReconnectCancel>,
) -> Result<(), EngineError> {
    let check = || {
        if cancel.is_some_and(|cancel| cancel.check().is_err()) {
            return Err(EngineError::StartCancelled);
        }
        Ok(())
    };
    check()?;
    request(pipeline.upcast_ref(), None, cancel)?;
    let end = Instant::now() + Duration::from_nanos(timeout.nseconds());
    let (result, current, pending) = loop {
        check()?;
        let remaining = end.saturating_duration_since(Instant::now());
        let slice = if cancel.is_some() {
            remaining.min(Duration::from_millis(20))
        } else {
            remaining
        };
        let state = pipeline.state(gst::ClockTime::from_nseconds(slice.as_nanos() as u64));
        if !matches!(state.0, Ok(gst::StateChangeSuccess::Async)) || Instant::now() >= end {
            break state;
        }
    };
    let result = result.map_err(|error| {
        EngineError::Internal(format!("pipeline did not reach PLAYING: {error}"))
    })?;
    if settled(result, current, pending) {
        Ok(())
    } else {
        Err(timeout_error(timeout, result, current, pending))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(gst::Pipeline);

    impl Fixture {
        fn new(description: &str) -> Self {
            gst::init().unwrap();
            Self(gst::parse::launch(description).unwrap().downcast().unwrap())
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.0.set_state(gst::State::Null).unwrap();
        }
    }

    #[test]
    fn unfinished_async_transition_is_a_bounded_start_failure() {
        let fixture = Fixture::new("appsrc ! appsink");
        let result = start(&fixture.0, gst::ClockTime::from_mseconds(50), None);
        assert!(result.is_err(), "an unprerolled pipeline is not streaming");
        assert_ne!(fixture.0.current_state(), gst::State::Playing);
    }

    #[test]
    fn completed_playing_transition_is_accepted() {
        let fixture = Fixture::new("fakesrc num-buffers=1 ! fakesink sync=false");
        start(&fixture.0, gst::ClockTime::SECOND, None).unwrap();
        assert_eq!(fixture.0.current_state(), gst::State::Playing);
    }

    #[test]
    fn genuine_state_transition_failure_is_preserved() {
        let fixture = Fixture::new("filesrc location=/dev/null/nonexistent ! fakesink");
        assert!(start(&fixture.0, gst::ClockTime::SECOND, None).is_err());
    }
}
